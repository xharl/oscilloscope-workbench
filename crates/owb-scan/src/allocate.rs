//! Budget allocation.
//!
//! Splitting one frame budget over strokes is a largest-remainder problem: after a
//! common floor, the leftover samples are distributed proportionally to the stroke
//! weights, and the fractional remainders decide who gets the extra sample. The
//! split must be exact (the counts sum to the budget, never drift) and
//! deterministic (same input, same output, no dependence on float luck or hash
//! order).
//!
//! Implementation notes:
//!
//! - Floating point appears only when the caller's `f64` weights are turned into
//! integer weights (`scale_weights`); the largest weight is scaled to `2^62`.
//! From there on every decision — floors, remainders, ordering, leftover shares —
//! is exact integer arithmetic (`u128`), so the rounding can never drift or
//! depend on floating-point evaluation order.
//! - Ties between fractional parts go to the lower stroke index.
//! - Degenerate input never panics: empty weights return an empty vector, and
//! non-finite or non-positive weights count as zero (if every weight is zero the
//! strokes are weighted equally).

/// Split `budget` samples over strokes.
///
/// `weights` are the positive allocation weights (length, length x time-weight, or 1.0
/// for uniform — scaled by the caller). Every stroke gets at least `min_each`; the
/// total is exactly `budget` (largest-remainder rounding, deterministic). If
/// `budget < min_each * weights.len()`, the floor is lowered so the sum still equals
/// `budget` (no overflow, no drift).
///
/// Returns a vector with one count per weight; `sum(result) == budget` always holds
/// (also for `budget` 0 or 1 and for an empty weight list, which returns an empty
/// vector). `result.len() == weights.len()`.
pub fn allocate(weights: &[f64], budget: u32, min_each: u32) -> Vec<u32> {
    let n = weights.len();
    if n == 0 {
        return Vec::new();
    }

    // Work in u64/u128 so that `budget`, `len` and the weighted products can never
    // overflow. `budget <= u32::MAX` and the products below stay far inside u128.
    let budget = u64::from(budget);
    let n_u64 = n as u64;

    // Common floor. When the budget cannot afford `min_each` per stroke the floor
    // collapses (integer division rounds down), so the sum stays exactly `budget`.
    let floor = u64::from(min_each).min(budget / n_u64);
    let remaining = budget - floor * n_u64;

    // Deterministic integer weights, max weight ~ 2^62.
    let scaled = scale_weights(weights);
    let sum_w: u128 = scaled.iter().map(|&w| u128::from(w)).sum();

    let mut counts: Vec<u64> = Vec::with_capacity(n);
    let mut remainders: Vec<(u128, usize)> = Vec::with_capacity(n);
    let mut assigned: u64 = 0;
    for (i, &w) in scaled.iter().enumerate() {
        // `numer <= u32::MAX * 2^62`, i.e. below 2^94 — safe in u128. The quotient is
        // at most `remaining` (<= u32::MAX), so the cast to u64 cannot truncate.
        let numer = u128::from(remaining) * u128::from(w);
        let base = (numer / sum_w) as u64;
        let frac = numer % sum_w;
        counts.push(base);
        assigned += base; // <= remaining by construction
        remainders.push((frac, i));
    }

    // Give one extra sample to the strokes with the largest fractional parts.
    // `assigned <= remaining` and `remaining - assigned < n`, so this is a
    // well-defined number of +1 shares.
    let leftover = remaining - assigned;
    if leftover > 0 {
        // Largest fractional remainder first; ties -> lower stroke index.
        remainders.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for &(_, i) in remainders.iter().take(leftover as usize) {
            counts[i] += 1;
        }
    }

    // floor + share per stroke; total is exactly `budget`, so each count fits u32.
    counts.into_iter().map(|c| (floor + c) as u32).collect()
}

/// Turn the caller's `f64` weights into deterministic integer weights.
///
/// The largest positive weight maps to `2^62` (exactly), everything else is scaled
/// by the same factor and rounded to the nearest integer. Scaling by the ratio to
/// the maximum keeps the conversion meaningful for weights spanning many orders of
/// magnitude. Negative, NaN and infinite weights contribute zero; when no weight is
/// positive all strokes are weighted equally.
fn scale_weights(weights: &[f64]) -> Vec<u64> {
    // Largest weight maps to this value; leaves the whole range below `u64::MAX`
    // free for rounding, and the u128 products in `allocate` have ample headroom.
    const SCALE: f64 = (1u64 << 62) as f64;

    let mut max_w = 0.0_f64;
    for &w in weights {
        if w.is_finite() && w > max_w {
            max_w = w;
        }
    }
    if max_w <= 0.0 {
        // No usable weight: uniform split (largest remainder then reduces to
        // distributing the leftover one sample per stroke, lowest indices first).
        return vec![1; weights.len()];
    }

    weights
        .iter()
        .map(|&w| {
            if !w.is_finite() || w <= 0.0 {
                0
            } else {
                // `w / max_w` is in (0, 1], so `scaled` is in (0, 2^62] and cannot
                // overflow; the largest weight is exactly `2^62` after rounding.
                (w / max_w * SCALE).round() as u64
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::allocate;

    /// The floor the contract prescribes for a given shape.
    fn floor_for(n: usize, budget: u32, min_each: u32) -> u32 {
        min_each.min(budget / n as u32)
    }

    /// Contract ideal for stroke `i` after the floor: `remaining * w_i / sum(w)`
    /// (equal share when the weights sum to zero). Mirrors the contract's
    /// sanitisation: non-finite and non-positive weights count as zero.
    fn ideal_for(weights: &[f64], i: usize, budget: u32, floor: u32) -> f64 {
        let sanitized = |w: f64| if w.is_finite() && w > 0.0 { w } else { 0.0 };
        let remaining = f64::from(budget - floor * weights.len() as u32);
        let sum: f64 = weights.iter().map(|&w| sanitized(w)).sum();
        if sum <= 0.0 {
            remaining / weights.len() as f64
        } else {
            remaining * sanitized(weights[i]) / sum
        }
    }

    fn check_contract(weights: &[f64], budget: u32, min_each: u32) -> Vec<u32> {
        let got = allocate(weights, budget, min_each);
        assert_eq!(got.len(), weights.len());
        let sum: u64 = got.iter().map(|&v| u64::from(v)).sum();
        assert_eq!(sum, u64::from(budget), "sum must equal budget");
        let floor = floor_for(weights.len(), budget, min_each);
        for (i, &v) in got.iter().enumerate() {
            assert!(
                v >= floor,
                "value {v} at {i} below floor {floor} (budget {budget}, min_each {min_each})"
            );
            let ideal = ideal_for(weights, i, budget, floor);
            // Acceptance: |value - ideal| <= 1 + floor (with `ideal` on the
            // post-floor remainder, as the brief defines it).
            assert!(
                (f64::from(v) - ideal).abs() <= 1.0 + f64::from(floor) + 1e-9,
                "value {v} deviates from ideal {ideal} by more than 1 + floor ({floor}) at {i}"
            );
            // The real largest-remainder guarantee is tighter: the non-floor share
            // is within one sample of its proportional ideal.
            let share_ideal = ideal + f64::from(floor);
            assert!(
                (f64::from(v) - share_ideal).abs() <= 1.0 + 1e-9,
                "value {v} deviates from floor + share ideal {share_ideal} by more than 1 at {i}"
            );
        }
        got
    }

    #[test]
    fn allocate_empty_weights_returns_empty() {
        assert!(allocate(&[], 0, 0).is_empty());
        assert!(allocate(&[], 1, 0).is_empty());
        assert!(allocate(&[], 1000, 16).is_empty());
    }

    #[test]
    fn allocate_sum_equals_budget_for_common_budgets() {
        let weights = [0.5_f64, 1.0, 2.0, 3.5, 0.25, 1.0];
        for &budget in &[0_u32, 1, 7, 1600, 100_000] {
            check_contract(&weights, budget, 2);
        }
    }

    #[test]
    fn allocate_budget_zero_is_all_zero() {
        let weights = [1.0_f64, 2.0, 3.0];
        assert_eq!(allocate(&weights, 0, 5), vec![0, 0, 0]);
    }

    #[test]
    fn allocate_budget_one_gives_one_sample() {
        let weights = [4.0_f64, 2.0, 1.0];
        // floor = min(0, 1/3) = 0; one sample goes to the largest weight.
        assert_eq!(allocate(&weights, 1, 0), vec![1, 0, 0]);
        assert_eq!(allocate(&[1.0, 1.0, 1.0], 1, 0), vec![1, 0, 0]);
    }

    #[test]
    fn allocate_respects_floor_and_error_bound() {
        let weights = [0.1_f64, 3.0, 0.7, 9.5, 2.2, 0.4, 1.1];
        for &budget in &[2_u32, 13, 160, 1600, 48_000] {
            for &min_each in &[0_u32, 1, 3, 17] {
                check_contract(&weights, budget, min_each);
            }
        }
    }

    #[test]
    fn allocate_budget_below_min_each_still_sums_to_budget() {
        // Acceptance case: budget 5, 10 strokes, min_each 2. The floor is lowered
        // to 5 / 10 = 0, so no stroke can receive min_each and the sum is still 5.
        let weights = [1.0_f64; 10];
        let got = check_contract(&weights, 5, 2);
        assert_eq!(got.iter().filter(|&&v| v > 0).count(), 5);
        assert!(got.iter().all(|&v| v <= 1));

        // Same, with unequal weights and budget smaller than the per-stroke floor.
        let weights = [9.0_f64, 1.0, 4.0, 2.0];
        let got = check_contract(&weights, 3, 50);
        assert_eq!(got.iter().sum::<u32>(), 3);
    }

    #[test]
    fn allocate_largest_remainder_ties_go_to_lower_index() {
        // floor 1, remaining 7: 7/3 = 2.33 each -> base 2, leftover 1. All fractional
        // parts tie, so the lower index takes it.
        assert_eq!(allocate(&[1.0, 1.0, 1.0], 10, 1), vec![4, 3, 3]);

        // budget 2 with three equal strokes -> one sample to the first two indices.
        assert_eq!(allocate(&[1.0, 1.0, 1.0], 2, 0), vec![1, 1, 0]);
    }

    #[test]
    fn allocate_proportional_split() {
        // Exact multiples: 3:1 weights, budget 8 -> 6 / 2.
        assert_eq!(allocate(&[3.0, 1.0], 8, 0), vec![6, 2]);

        // Floor 4 each binds (budget / len is 533), the rest goes proportionally.
        let got = allocate(&[5.0, 2.5, 1.0], 1600, 4);
        assert_eq!(got.iter().sum::<u32>(), 1600);
        assert!(got[0] > got[1] && got[1] > got[2]);
        assert!(got[2] >= 4);
    }

    #[test]
    fn allocate_zero_weights_are_uniform() {
        let got = check_contract(&[0.0, 0.0, 0.0], 7, 1);
        assert_eq!(got, vec![3, 2, 2]);

        let got = check_contract(&[0.0, 0.0], 1600, 0);
        assert_eq!(got, vec![800, 800]);
    }

    #[test]
    fn allocate_single_stroke_gets_whole_budget() {
        assert_eq!(allocate(&[7.5], 0, 3), vec![0]);
        assert_eq!(allocate(&[7.5], 1, 3), vec![1]);
        assert_eq!(allocate(&[7.5], 1600, 3), vec![1600]);
    }

    #[test]
    fn allocate_non_finite_and_negative_weights_are_safe() {
        let weights = [f64::NAN, -3.0, f64::INFINITY, 2.0, f64::NEG_INFINITY, 0.0];
        let got = check_contract(&weights, 100, 1);
        assert_eq!(got.iter().sum::<u32>(), 100);
        // Only the finite positive weight above zero participates: it gets everything
        // beyond the floor (floor 1 + 94 of the remaining 94).
        assert_eq!(got[3], 95);

        // All-bad weights fall back to uniform; no panic on infinities alone.
        let got = check_contract(&[f64::NAN, f64::INFINITY, f64::NEG_INFINITY], 10, 0);
        assert_eq!(got.iter().sum::<u32>(), 10);
    }

    #[test]
    fn allocate_is_deterministic() {
        let weights = [0.3_f64, 1.7, 2.9, 0.05, 4.1, 1.0, 3.3];
        let first = allocate(&weights, 100_000, 3);
        for _ in 0..8 {
            assert_eq!(allocate(&weights, 100_000, 3), first);
        }
    }

    #[test]
    fn allocate_large_budget_stays_exact() {
        let weights = [1.0_f64, 2.0, 3.0, 4.0];
        let got = check_contract(&weights, u32::MAX, 2);
        assert_eq!(
            got.iter().map(|&v| u64::from(v)).sum::<u64>(),
            u64::from(u32::MAX)
        );
    }
}
