//! Stroke visit order.
//!
//! `solve` builds a visit order with a deterministic nearest-neighbour pass
//! (start at stroke 0, ties -> lower index) followed by 2-opt improvement;
//! `travel` scores such an order. Stroke direction is fixed (no stroke
//! reversal in v1), so every stroke is entered at `pts[0]` and left at its
//! last point — a 2-opt move may reorder strokes but never reverses one.
//! Because of that, reversing a slice of the sequence also reverses the
//! direction of the travel edges *inside* the slice; the gain below accounts
//! for them exactly, so an accepted move always lowers `travel` (never
//! "improves" by an approximation and then measures worse).

use owb_core::geo::{Geo, Stroke, P3};

/// 2-opt stops after a pass with no improving move, or after this many passes.
const MAX_2OPT_PASSES: usize = 100;

/// Columns screened with one compare when 2-opt looks for its best move (issue #61):
/// the per-pass ceiling is pre-reduced to a maximum over groups of this many
/// positions, so screening costs `n^2 / SCREEN_BLOCK` compares instead of `n^2`.
const SCREEN_BLOCK: usize = 64;

/// Euclidean distance in user units (`f64` geometry, z included).
fn dist(a: P3, b: P3) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let dz = b[2] - a[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// Chebyshev (largest coordinate gap) distance: a metric that never exceeds
/// [`dist`] and costs three subtractions and two compares instead of a `sqrt`.
/// Used only to reject 2-opt pairs whose two new edges cannot both be short
/// enough to beat the best gain (issue #105).
fn cheb(a: P3, b: P3) -> f64 {
    let dx = (b[0] - a[0]).abs();
    let dy = (b[1] - a[1]).abs();
    let dz = (b[2] - a[2]).abs();
    dx.max(dy).max(dz)
}

/// Beam entry point of a stroke: `pts[0]`; the origin for a stroke with no points.
fn stroke_start(s: &Stroke) -> P3 {
    s.pts.first().copied().unwrap_or([0.0; 3])
}

/// Beam exit point of a stroke: the last point; the origin for a stroke with no points.
fn stroke_end(s: &Stroke) -> P3 {
    s.pts.last().copied().unwrap_or([0.0; 3])
}

/// Visit order as indices into `geo.strokes`: nearest-neighbour + 2-opt, deterministic.
pub fn solve(geo: &Geo) -> Vec<usize> {
    let n = geo.strokes.len();
    if n <= 1 {
        // Empty geometry -> no moves; a single stroke -> the only order.
        return (0..n).collect();
    }

    let starts: Vec<P3> = geo.strokes.iter().map(stroke_start).collect();
    let ends: Vec<P3> = geo.strokes.iter().map(stroke_end).collect();

    let mut order = nearest_neighbour(&starts, &ends);
    two_opt(&starts, &ends, &mut order);
    order
}

/// Total travel between consecutive strokes for a visit order
/// (end of stroke i -> start of stroke i+1; no closing move). Used by tests.
pub fn travel(geo: &Geo, order: &[usize]) -> f64 {
    let n = geo.strokes.len();
    let mut total = 0.0;
    for hop in order.windows(2) {
        let (a, b) = (hop[0], hop[1]);
        // Out-of-range indices are skipped rather than panicking.
        if a >= n || b >= n {
            continue;
        }
        total += dist(stroke_end(&geo.strokes[a]), stroke_start(&geo.strokes[b]));
    }
    total
}

/// Nearest-neighbour construction from stroke 0; equal distances -> lower index.
fn nearest_neighbour(starts: &[P3], ends: &[P3]) -> Vec<usize> {
    let n = starts.len();
    let mut order = Vec::with_capacity(n);
    let mut visited = vec![false; n];
    let mut at = 0usize;
    while order.len() < n {
        visited[at] = true;
        order.push(at);
        if order.len() == n {
            break;
        }
        let mut next = usize::MAX;
        let mut best = f64::INFINITY;
        for (j, &s) in starts.iter().enumerate() {
            if visited[j] {
                continue;
            }
            let d = dist(ends[at], s);
            // `next == usize::MAX` keeps the first unvisited index even when
            // every distance is NaN, so the loop always makes progress.
            if next == usize::MAX || d < best {
                best = d;
                next = j;
            }
        }
        at = next;
    }
    order
}

/// 2-opt over the sequence (one best move per pass, deterministic tie-break:
/// lowest `i`, then lowest `j`). Stop after an improving-move-free pass or
/// `MAX_2OPT_PASSES` passes.
///
/// The scan over all `O(n^2)` moves of a pass is what made a few thousand Hershey
/// strokes take minutes (issue #61), so a move is only *evaluated* when it could
/// still beat the best gain found so far. Every gain is bounded above by an `O(1)`
/// arithmetic expression — the move's old edges minus its internal reversed edges,
/// dropping the two new edges (both distances are `>= 0`):
///
/// ```text
/// gain(i, j) <= (a[j] - a[i]) + [i > 0] fwd[i-1] + [j+1 < n] fwd[j]
/// == base(i) + ceiling[j],        a[k] == pf[k] - pr[k]
/// ```
///
/// A pair whose ceiling is at or below the current best gain (minus a rounding
/// margin) cannot be the strict improvement the pass is looking for, so skipping it
/// leaves the accepted move — and therefore the whole tour — bit-for-bit unchanged.
/// On Hershey text with varied glyphs this skips ~98% of the pairs.
///
/// On a *congruent* lattice (`'A' * 800`) no ceiling can screen: every move's gain is
/// the same tiny value, so the best gain is tiny too and the bound — loose by the two
/// dropped new edges — stays above it (issue #105). There the pass is decided by the
/// second test: a move can only beat the best gain when both new edges are shorter
/// than the old edges they replace, so
///
/// ```text
/// gain > best  <=>  d(prev, start_j) + d(end_i, start_j+1) < old - best - (pr[j] - pr[i])
/// ```
///
/// and each new edge is bounded below by the Chebyshev norm of the same gap, which
/// costs three subtractions instead of a `sqrt`. That rejects >99.9% of the congruent
/// pairs arithmetically: a pass at 2400 strokes evaluates ~800 pairs exactly instead
/// of ~1.28M.
fn two_opt(starts: &[P3], ends: &[P3], order: &mut [usize]) {
    let n = order.len();
    if n < 3 {
        return;
    }

    // Edge costs of the current sequence and their prefix sums. Reversing
    // positions `i..=j` turns every internal edge `a -> b` into `b -> a`, so
    // the internal delta is `pr[j] - pr[i]` minus `pf[j] - pf[i]` in O(1).
    let mut fwd = vec![0.0f64; n - 1];
    let mut rev = vec![0.0f64; n - 1];
    let mut pf = vec![0.0f64; n];
    let mut pr = vec![0.0f64; n];
    // Per-pass scratch for the gain ceiling (see the doc comment above).
    let mut a = vec![0.0f64; n];
    let mut ceiling = vec![0.0f64; n];
    // `row_max[i]` = the largest ceiling over positions `i..n`: lets a whole `i`
    // row of moves be skipped with one compare. Suffix maxima, so `i + 1` is the
    // first column of that row (`row_max[n]` is empty and sorts below everything).
    let mut row_max = vec![f64::NEG_INFINITY; n + 1];
    // Two more levels of the same ceiling — `SCREEN_BLOCK` columns at a time — so
    // screening a pass costs `n^2 / SCREEN_BLOCK` compares, not `n^2`.
    let n_blocks = n.div_ceil(SCREEN_BLOCK);
    let mut block_max = vec![f64::NEG_INFINITY; n_blocks];
    // Start/end point of the stroke at each position, refreshed every pass: the
    // cheap new-edge test reads them per column, and re-indexing `order` for every
    // comparison is half the cost of a rejected pair in a debug build.
    let mut col_start = vec![[0.0f64; 3]; n];
    let mut col_end = vec![[0.0f64; 3]; n];

    for _pass in 0..MAX_2OPT_PASSES {
        pf[0] = 0.0;
        pr[0] = 0.0;
        for k in 0..n {
            col_start[k] = starts[order[k]];
            col_end[k] = ends[order[k]];
        }
        for k in 0..n - 1 {
            fwd[k] = dist(col_end[k], col_start[k + 1]);
            rev[k] = dist(col_end[k + 1], col_start[k]);
            pf[k + 1] = pf[k] + fwd[k];
            pr[k + 1] = pr[k] + rev[k];
        }

        // A move must beat floating-point noise to count as an improvement.
        let eps = 1e-12 * pf[n - 1].abs().max(1.0);
        // Rounding margin for the ceiling: it reassociates the same sums the gain
        // uses, so it can only be loose by a few ulps — ten `eps` (1e-11 of the
        // travel) is four orders of magnitude above that, and costs no pruning
        // power because a real improvement clears `eps` by far more.
        let prune_below = 10.0 * eps;

        for k in 0..n {
            a[k] = pf[k] - pr[k];
            // The last position has no outgoing edge, so no `fwd[j]` term.
            ceiling[k] = a[k] + if k + 1 < n { fwd[k] } else { 0.0 };
        }
        row_max[n - 1] = ceiling[n - 1];
        for k in (0..n - 1).rev() {
            row_max[k] = row_max[k + 1].max(ceiling[k]);
        }
        for (b, slot) in block_max.iter_mut().enumerate() {
            let lo = b * SCREEN_BLOCK;
            let hi = (lo + SCREEN_BLOCK).min(n);
            let mut m = f64::NEG_INFINITY;
            for k in lo..hi {
                m = m.max(ceiling[k]);
            }
            *slot = m;
        }

        let mut best_gain = eps;
        let mut best: Option<(usize, usize)> = None;
        for i in 0..n {
            // `base(i) + ceiling[j]` bounds every gain in row `i`; held as a budget so
            // that `ceiling[j] + row_room` is one add per pair — it is the largest sum
            // of new edges a move in this row may have and still beat the best gain
            // (plus the rounding margin). A non-positive value cannot beat it.
            let base = if i > 0 { fwd[i - 1] - a[i] } else { -a[i] };
            let mut row_room = base - best_gain + prune_below;
            if row_room + row_max[i + 1] <= 0.0 {
                continue;
            }
            // Row-constant ends of the two edges a reversal of `i..=j` creates.
            let prev_end = if i > 0 { Some(col_end[i - 1]) } else { None };
            let cur_end = col_end[i];
            for (b, &bm) in block_max.iter().enumerate() {
                if row_room + bm <= 0.0 {
                    continue;
                }
                // The block's own max still includes columns `<= i`; scanning them
                // would be wasted, so start at `i + 1` and let the per-pair ceiling
                // reject the rest.
                let lo = (b * SCREEN_BLOCK).max(i + 1);
                let hi = ((b + 1) * SCREEN_BLOCK).min(n);
                for j in lo..hi {
                    let mut room = ceiling[j] + row_room;
                    if room <= 0.0 {
                        continue;
                    }
                    // Chebyshev (`max |d|`) never exceeds the Euclidean distance and has
                    // no rounding of its own, so it can reject the pair before either
                    // `sqrt` is paid for. NaN gaps compare false and fall through to the
                    // exact evaluation, which is what the unscreened scan does too.
                    if let Some(prev_end) = prev_end {
                        let d = cheb(prev_end, col_start[j]);
                        if d >= room {
                            continue;
                        }
                        room -= d;
                    }
                    if j + 1 < n && cheb(cur_end, col_start[j + 1]) >= room {
                        continue;
                    }
                    let mut old = pf[j] - pf[i];
                    let mut new = pr[j] - pr[i];
                    if let Some(prev_end) = prev_end {
                        old += fwd[i - 1];
                        new += dist(prev_end, col_start[j]);
                    }
                    if j + 1 < n {
                        old += fwd[j];
                        new += dist(cur_end, col_start[j + 1]);
                    }
                    let gain = old - new;
                    // Strict `>` over an ascending (i, j) scan keeps the first,
                    // i.e. lowest-index, move among equal gains. Screening only
                    // drops pairs that cannot beat the best gain, so the pairs that
                    // could ever be accepted are still seen in that same order.
                    if gain > best_gain {
                        best_gain = gain;
                        best = Some((i, j));
                        // The rest of this row may now be screened against the
                        // better gain; the next row rederives `row_room` anyway.
                        row_room = base - best_gain + prune_below;
                    }
                }
            }
        }

        match best {
            Some((i, j)) => order[i..=j].reverse(),
            None => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::GeoBuilder;

    fn assert_permutation(order: &[usize], n: usize) {
        assert_eq!(order.len(), n, "order length");
        let mut seen = vec![false; n];
        for &i in order {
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

    /// `chars` glyphs of three strokes each (~3 strokes per character — the shape of
    /// input issue #61 was filed on), 40 glyphs per line, laid out on a glyph grid
    /// with a deterministic little jitter in the ink so no two strokes are exactly
    /// congruent (real font glyphs are not either).
    fn text_like_geo(chars: usize) -> Geo {
        const PER_LINE: usize = 40;
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut b = GeoBuilder::new();
        for i in 0..chars {
            let (col, row) = (i % PER_LINE, i / PER_LINE);
            let x = col as f64 * 1.2;
            let y = -(row as f64) * 2.0;
            // An `A` in glyph units — two legs and a crossbar — squashed a little.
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
        assert_eq!(solve(&geo), Vec::<usize>::new());
        assert_eq!(travel(&geo, &[]), 0.0);
    }

    #[test]
    fn order_single_stroke_is_index_zero() {
        let mut b = GeoBuilder::new();
        b.polyline(&[(1.0, 2.0), (3.0, 4.0)], 1.0, 0);
        assert_eq!(solve(&b.build()), vec![0]);
        // A single-point stroke is still one stroke.
        let mut c = GeoBuilder::new();
        c.stroke(vec![[0.0, 0.0, 0.0]], 1.0, 0);
        assert_eq!(solve(&c.build()), vec![0]);
    }

    #[test]
    fn order_two_strokes_visits_both() {
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (1.0, 0.0)], 1.0, 0);
        b.polyline(&[(3.0, 0.0), (4.0, 0.0)], 1.0, 0);
        assert_eq!(solve(&b.build()), vec![0, 1]);
    }

    #[test]
    fn order_is_a_permutation_of_all_strokes() {
        for n in [2usize, 3, 7, 40, 120] {
            let geo = scatter_geo(n);
            assert_permutation(&solve(&geo), n);
        }
        assert_permutation(&solve(&grid_geo(4, 6)), 24);
    }

    #[test]
    fn order_grid_4x6_beats_naive_travel() {
        let geo = grid_geo(4, 6);
        assert_eq!(geo.strokes.len(), 24);
        let naive: Vec<usize> = (0..24).collect();
        let solved = solve(&geo);
        assert_permutation(&solved, 24);

        let t_naive = travel(&geo, &naive);
        let t_solved = travel(&geo, &solved);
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
    fn order_beats_import_order_on_scattered_sets() {
        for n in [8usize, 25, 60, 150] {
            let geo = scatter_geo(n);
            let identity: Vec<usize> = (0..n).collect();
            let solved = solve(&geo);
            let t_identity = travel(&geo, &identity);
            let t_solved = travel(&geo, &solved);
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
    fn order_two_opt_never_worsens_nearest_neighbour() {
        for geo in [scatter_geo(30), scatter_geo(90), grid_geo(4, 6)] {
            let n = geo.strokes.len();
            assert!(n >= 3);
            let starts: Vec<P3> = geo.strokes.iter().map(stroke_start).collect();
            let ends: Vec<P3> = geo.strokes.iter().map(stroke_end).collect();

            let mut order = nearest_neighbour(&starts, &ends);
            assert_permutation(&order, n);
            let t_nn = travel(&geo, &order);
            two_opt(&starts, &ends, &mut order);
            assert_permutation(&order, n);
            let t_opt = travel(&geo, &order);

            assert!(
                t_opt <= t_nn + 1e-9,
                "2-opt worsened travel: {t_opt} > {t_nn}"
            );
            assert!(t_opt < t_nn, "2-opt found no improvement on n={n}");
            assert_eq!(order, solve(&geo));
        }
    }

    #[test]
    fn order_nearest_neighbour_breaks_ties_by_lower_index() {
        // Stroke 0 ends at the origin; strokes 1 and 2 start exactly 1.0 away
        // on opposite sides, so the tie must pick index 1.
        let starts = vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [-1.0, 0.0, 0.0]];
        let ends = vec![[0.0, 0.0, 0.0], [5.0, 5.0, 0.0], [-5.0, -5.0, 0.0]];
        assert_eq!(nearest_neighbour(&starts, &ends), vec![0, 1, 2]);
    }

    #[test]
    fn order_solve_is_stable_when_every_hop_ties() {
        // Four coincident zero-length strokes: every order costs 0.0, so the
        // deterministic answer is the index order and no 2-opt move applies.
        let mut b = GeoBuilder::new();
        for _ in 0..4 {
            b.polyline(&[(1.0, 1.0), (1.0, 1.0)], 1.0, 0);
        }
        let geo = b.build();
        assert_eq!(solve(&geo), vec![0, 1, 2, 3]);
        assert_eq!(travel(&geo, &solve(&geo)), 0.0);
    }

    #[test]
    fn order_survives_degenerate_strokes() {
        let mut b = GeoBuilder::new();
        b.stroke(vec![], 1.0, 0); // no points at all
        b.stroke(vec![[0.0, 0.0, 0.0]], 1.0, 0); // single point
        b.polyline(&[(2.0, 0.0), (2.0, 0.0)], 1.0, 0); // zero length
        b.polyline(&[(-1.0, 3.0), (-1.0, 4.0)], 1.0, 0);
        let geo = b.build();

        let order = solve(&geo);
        assert_permutation(&order, 4);
        let t = travel(&geo, &order);
        assert!(t.is_finite(), "travel {t}");
        // Out-of-range indices in a caller-supplied order must not panic.
        assert_eq!(travel(&geo, &[0, 99]), 0.0);
        assert!(travel(&geo, &[99, 0]).is_finite());
    }

    #[test]
    fn order_travel_measures_end_to_start_hops() {
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (1.0, 0.0)], 1.0, 0);
        b.polyline(&[(3.0, 0.0), (4.0, 0.0)], 1.0, 0);
        let geo = b.build();

        assert!((travel(&geo, &[0, 1]) - 2.0).abs() < 1e-12);
        assert!((travel(&geo, &[1, 0]) - 4.0).abs() < 1e-12);
        assert_eq!(travel(&geo, &[]), 0.0);
        assert_eq!(travel(&geo, &[0]), 0.0);
        assert_eq!(travel(&geo, &[1]), 0.0);
    }

    #[test]
    fn order_closed_stroke_starts_at_first_point() {
        let mut b = GeoBuilder::new();
        b.stroke_closed(
            vec![[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [2.0, 2.0, 0.0]],
            1.0,
            0,
        );
        b.polyline(&[(5.0, 5.0), (6.0, 5.0)], 1.0, 0);
        let geo = b.build();

        // Travel leaves from the last point, (2, 2), and enters at pts[0] of the
        // next stroke; the implied closing segment is not used.
        assert!((travel(&geo, &[0, 1]) - 18.0f64.sqrt()).abs() < 1e-12);
        assert!((travel(&geo, &[1, 0]) - 61.0f64.sqrt()).abs() < 1e-12);
        assert_eq!(solve(&geo), vec![0, 1]);
    }

    // ---------------------------------------------- #61: exact, bounded 2-opt

    /// The pre-#61 2-opt: every `(i, j)` pair evaluated, no screening. Kept as the
    /// oracle the fast path must reproduce move for move.
    fn two_opt_plain(starts: &[P3], ends: &[P3], order: &mut [usize]) {
        let n = order.len();
        if n < 3 {
            return;
        }
        let mut fwd = vec![0.0f64; n - 1];
        let mut rev = vec![0.0f64; n - 1];
        let mut pf = vec![0.0f64; n];
        let mut pr = vec![0.0f64; n];

        for _pass in 0..MAX_2OPT_PASSES {
            pf[0] = 0.0;
            pr[0] = 0.0;
            for k in 0..n - 1 {
                fwd[k] = dist(ends[order[k]], starts[order[k + 1]]);
                rev[k] = dist(ends[order[k + 1]], starts[order[k]]);
                pf[k + 1] = pf[k] + fwd[k];
                pr[k + 1] = pr[k] + rev[k];
            }
            let eps = 1e-12 * pf[n - 1].abs().max(1.0);
            let mut best_gain = eps;
            let mut best: Option<(usize, usize)> = None;
            for i in 0..n {
                for j in i + 1..n {
                    let mut old = pf[j] - pf[i];
                    let mut new = pr[j] - pr[i];
                    if i > 0 {
                        old += fwd[i - 1];
                        new += dist(ends[order[i - 1]], starts[order[j]]);
                    }
                    if j + 1 < n {
                        old += fwd[j];
                        new += dist(ends[order[i]], starts[order[j + 1]]);
                    }
                    let gain = old - new;
                    if gain > best_gain {
                        best_gain = gain;
                        best = Some((i, j));
                    }
                }
            }
            match best {
                Some((i, j)) => order[i..=j].reverse(),
                None => return,
            }
        }
    }

    /// `solve` with the unscreened 2-opt: the reference answer.
    fn solve_plain(geo: &Geo) -> Vec<usize> {
        let n = geo.strokes.len();
        if n <= 1 {
            return (0..n).collect();
        }
        let starts: Vec<P3> = geo.strokes.iter().map(stroke_start).collect();
        let ends: Vec<P3> = geo.strokes.iter().map(stroke_end).collect();
        let mut order = nearest_neighbour(&starts, &ends);
        two_opt_plain(&starts, &ends, &mut order);
        order
    }

    /// #61: the screened scan must accept exactly the same moves as the plain one, so
    /// the visit order is identical, not merely as good.
    #[test]
    fn issue_61_screened_two_opt_matches_the_plain_scan() {
        let mut cases = vec![
            ("grid", grid_geo(4, 6)),
            ("scatter-40", scatter_geo(40)),
            ("scatter-120", scatter_geo(120)),
            ("scatter-250", scatter_geo(250)),
            ("text-30", text_like_geo(30)),
        ];
        // Degenerate shapes: no points, one point, zero length, coincident strokes.
        let mut b = GeoBuilder::new();
        b.stroke(vec![], 1.0, 0);
        b.stroke(vec![[0.0, 0.0, 0.0]], 1.0, 0);
        b.polyline(&[(2.0, 0.0), (2.0, 0.0)], 1.0, 0);
        for _ in 0..5 {
            b.polyline(&[(1.0, 1.0), (1.0, 1.0)], 1.0, 0);
        }
        b.polyline(&[(-1.0, 3.0), (-1.0, 4.0)], 1.0, 0);
        cases.push(("degenerate", b.build()));

        for (name, geo) in cases {
            let fast = solve(&geo);
            let plain = solve_plain(&geo);
            assert_eq!(
                fast, plain,
                "{name}: screened 2-opt changed the visit order"
            );
            assert_eq!(travel(&geo, &fast), travel(&geo, &plain), "{name}: travel");
        }
    }

    /// #61: ordering a text-sized stroke set (~1200 strokes, 3 per character) must
    /// stay off the quadratic path. Measured in a debug build: ~0.5 s here after the
    /// fix, ~5.1 s before it (100 passes × every `n^2 / 2` pair, two `dist` calls
    /// each): the bound sits between the two with room for a loaded machine.
    #[test]
    fn issue_61_text_sized_geometry_orders_in_bounded_time() {
        let geo = text_like_geo(400);
        assert_eq!(geo.strokes.len(), 1200);

        let started = std::time::Instant::now();
        let order = solve(&geo);
        let took = started.elapsed();

        assert_permutation(&order, 1200);
        // Visible with `cargo test -p owb-scan issue_61 -- --nocapture`.
        eprintln!("#61: ordered {} strokes in {took:?}", geo.strokes.len());
        assert!(
            took < std::time::Duration::from_secs(4),
            "ordering {} strokes took {took:?}, which is the quadratic 2-opt scan again",
            geo.strokes.len()
        );
        // The bounded scan still improves on the import order, not just permutes it.
        let naive: Vec<usize> = (0..1200).collect();
        assert!(travel(&geo, &order) < travel(&geo, &naive));
    }

    // ---------------------------------- #105: the congruent lattice of `'A' * n`

    /// `chars` glyphs of three strokes each, laid out on a *congruent* grid: every
    /// glyph is the same three strokes translated, with no ink jitter (unlike
    /// `text_like_geo`), so every hop between equal glyphs has exactly the same
    /// length. This is the `'A' * 800` input of issue #105, where no ceiling can
    /// screen and every move's gain is the same tiny value.
    fn congruent_text_geo(chars: usize) -> Geo {
        const PER_LINE: usize = 40;
        let (wide, tall, bar) = (0.6f64, 1.0f64, 0.4f64);
        let mut b = GeoBuilder::new();
        for i in 0..chars {
            let (col, row) = (i % PER_LINE, i / PER_LINE);
            let x = col as f64 * 1.2;
            let y = -(row as f64) * 2.0;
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

    /// #105: the new-edge budget test must keep a congruent lattice's tour identical to
    /// the unscreened scan, not merely as good. This is the case the `base + ceiling`
    /// screen cannot help with (every move's gain is the same tiny value), so it is
    /// where a wrong rejection shows up first: first on a grid of identical strokes,
    /// then on identical-glyph text at several sizes.
    #[test]
    fn issue_105_congruent_lattice_matches_the_plain_scan() {
        let cases = vec![
            ("grid-24x24", grid_geo(24, 24)),
            ("congruent-text-2", congruent_text_geo(2)),
            ("congruent-text-5", congruent_text_geo(5)),
            ("congruent-text-40", congruent_text_geo(40)),
            ("congruent-text-120", congruent_text_geo(120)),
            ("congruent-text-200", congruent_text_geo(200)),
        ];
        for (name, geo) in cases {
            let fast = solve(&geo);
            let plain = solve_plain(&geo);
            assert_eq!(fast, plain, "{name}: budget test changed the visit order");
            assert_eq!(travel(&geo, &fast), travel(&geo, &plain), "{name}: travel");
        }
    }
}
