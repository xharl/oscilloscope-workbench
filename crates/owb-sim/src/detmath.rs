//! Platform-independent `f64` transcendentals for the lookup tables (issue #46).
//!
//! `f64::exp` and `f64::powf` come from the platform's libm and may differ by an ulp
//! between the Linux and Windows builds this repo gates on — enough to flip an 8-bit
//! rounding boundary in the tone-map / sRGB tables, which would make the golden PNGs
//! differ across platforms. Every function here is built from IEEE-754 basic arithmetic
//! (`+`, `-`, `*`, `/`) and bit manipulation only — no libm, no FMA (Rust does not
//! contract floating-point operations) — so it is bit-for-bit identical on every target.
//!
//! Accuracy is within a few ulps of libm: max |Δ| against `f64::exp` on `[-32, 0]` is
//! 1.1e-16, and every entry of both lookup tables built from these functions matches the
//! libm-built table on Linux bit for bit (`crt::tests::issue_46_*`).

/// `ln 2` split so `k · LN2_HI` is exact for the small integer `k` used here (Cody–Waite
/// range reduction): `LN2_HI` has 32 significant bits, `LN2_LO` carries the rest.
const LN2_HI: f64 = 0.693_147_180_369_123_8;
const LN2_LO: f64 = 1.908_214_929_270_587_7e-10;
const INV_LN2: f64 = std::f64::consts::LOG2_E;

/// `e^t` for the range the tables need (`|t| ≤ 32`): Cody–Waite reduction by `ln 2` to
/// `r ∈ [-ln2/2, ln2/2]`, a degree-14 Taylor polynomial in `r` (tail ≤ 5e-18), and an
/// exact power-of-two scale.
#[inline]
pub(crate) fn exp(t: f64) -> f64 {
    let k = (t * INV_LN2).round();
    let r = (t - k * LN2_HI) - k * LN2_LO;
    // Horner on Σ rⁿ/n!, n = 0..=14. The coefficients are the nearest f64 to 1/n!.
    let mut p = 1.0 / 87_178_291_200.0; // 1/14!
    p = p * r + 1.0 / 6_227_020_800.0; // 1/13!
    p = p * r + 1.0 / 479_001_600.0; // 1/12!
    p = p * r + 1.0 / 39_916_800.0;
    p = p * r + 1.0 / 3_628_800.0;
    p = p * r + 1.0 / 362_880.0;
    p = p * r + 1.0 / 40_320.0;
    p = p * r + 1.0 / 5_040.0;
    p = p * r + 1.0 / 720.0;
    p = p * r + 1.0 / 120.0;
    p = p * r + 1.0 / 24.0;
    p = p * r + 1.0 / 6.0;
    p = p * r + 0.5;
    p = p * r + 1.0;
    p = p * r + 1.0;
    // 2^k as an exact normal f64 (k is in [-46, 0] here, so the biased exponent is in range).
    let scale = f64::from_bits(((k as i64 + 1023) as u64) << 52);
    p * scale
}

/// Natural log of a positive finite `x`: reduce to `m ∈ [√2/2, √2]` by exponent
/// stripping, then `ln m = 2·atanh((m−1)/(m+1))` with a 13-term series (|u| ≤ 0.1716,
/// tail ≤ 1e-19).
#[inline]
pub(crate) fn ln(x: f64) -> f64 {
    let bits = x.to_bits();
    let mut e = ((bits >> 52) & 0x7ff) as i64 - 1023;
    let mut m = f64::from_bits((bits & 0x000f_ffff_ffff_ffff) | 0x3ff0_0000_0000_0000);
    if m > std::f64::consts::SQRT_2 {
        m *= 0.5;
        e += 1;
    }
    let u = (m - 1.0) / (m + 1.0);
    let u2 = u * u;
    let mut term = u;
    let mut s = 0.0;
    for n in 0..13u32 {
        s += term / (2 * n + 1) as f64;
        term *= u2;
    }
    let ef = e as f64;
    ef * LN2_HI + (ef * LN2_LO + 2.0 * s)
}

/// `x^y = e^{y·ln x}` for positive finite `x` and finite `y`.
#[inline]
pub(crate) fn pow(x: f64, y: f64) -> f64 {
    exp(y * ln(x))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The deterministic `exp` tracks libm within a few ulps on the table's domain.
    /// (The tolerance is loose enough that a 1-ulp difference between platform libms
    /// — the very thing this module exists to remove — cannot fail the test.)
    #[test]
    fn det_exp_matches_libm() {
        for i in 0..=1_000_000u32 {
            let t = -32.0 * f64::from(i) / 1_000_000.0;
            let want = t.exp();
            let got = exp(t);
            let err = (got - want).abs();
            // Absolute against the value for t ≤ 0 (want ∈ [1e-14, 1]).
            assert!(
                err <= 4e-16,
                "exp({t}): det {got:e} vs libm {want:e} (|Δ| {err:e})"
            );
            assert!(
                err <= 4e-16 * want.max(1e-300),
                "exp({t}): relative error {err:e}"
            );
        }
    }

    /// `exp(ln(x))` returns `x` (within a few ulps) across the sRGB encode's domain.
    #[test]
    fn det_ln_round_trips_through_exp() {
        for i in 1..=1_000_000u32 {
            let x = f64::from(i) / 1_000_000.0;
            let back = exp(ln(x));
            let rel = (back - x).abs() / x;
            assert!(rel <= 4e-15, "x = {x}: exp(ln(x)) relative error {rel:e}");
            let l = ln(x);
            let libm = x.ln();
            assert!((l - libm).abs() <= 4e-15, "ln({x}): det {l} vs libm {libm}");
        }
    }

    /// `pow` tracks `powf` across the sRGB segment (`v ∈ [0.004, 1]`, exponent `1/2.4`).
    #[test]
    fn det_pow_matches_libm() {
        let y = 1.0 / 2.4;
        for i in 400..=1_000_000u32 {
            let v = f64::from(i) / 1_000_000.0;
            let got = pow(v, y);
            let want = v.powf(y);
            assert!(
                (got - want).abs() <= 4e-15,
                "pow({v}, 1/2.4): det {got:e} vs libm {want:e}"
            );
        }
    }
}
