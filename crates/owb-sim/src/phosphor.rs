//! Colour science for the CRT display: phosphor emission → CIE XYZ → linear sRGB → sRGB.
//!
//! Every constant here has a source (see `docs/crt-display.md`):
//!
//! - P31 (GH, ZnS:Cu) chromaticity — Phosphor Technology Ltd CRT phosphor table
//! (`P31-GH | GL29/N-C1 | ZnS:Cu | 0.287 | 0.521`).
//! - P31 emission band — Wolf & Deubel (1996), *P31 phosphor persistence at photopic mean
//! luminance level*: emission centered at 520 nm (fluorescence and phosphorescence alike);
//! the EIA table calls P31 "yellowish-green".
//! - CIE 1931 2° colour matching functions — Wyman, Sloan & Shirley (2013), *Simple Analytic
//! Approximations to the CIE XYZ Color Matching Functions*, JCGT 2(2), eq. 4 (multi-lobe
//! piecewise-Gaussian fit, Listing 1).
//! - sRGB — IEC 61966-2-1 transfer function and D65 primaries.

/// CIE 1931 2° chromaticity coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Xy {
    pub x: f64,
    pub y: f64,
}

/// P31 (GH, ZnS:Cu) green phosphor chromaticity — measured value from the Phosphor
/// Technology CRT phosphor table (`x = 0.287, y = 0.521`).
pub const P31_XY: Xy = Xy { x: 0.287, y: 0.521 };

/// Peak wavelength of the P31 emission band model, nm.
///
/// The literature gives 520 nm (Wolf & Deubel 1996) and the EIA "yellowish-green" label;
/// 530 nm with the 100 nm band width below reproduces the *measured* chromaticity.
pub const P31_PEAK_NM: f64 = 530.0;

/// Full width at half maximum of the P31 emission band model, nm.
pub const P31_FWHM_NM: f64 = 100.0;

/// Lower bound of the visible band the phosphor model covers, nm (band is exactly 0 below).
const BAND_LO_NM: f64 = 380.0;

/// Upper bound of the visible band the phosphor model covers, nm (band is exactly 0 above).
const BAND_HI_NM: f64 = 780.0;

/// Gaussian FWHM → standard deviation: `2·sqrt(2·ln 2)`.
const FWHM_TO_SIGMA: f64 = 2.3548200450309493;

/// The Gaussian lobe `exp(-t²/2)` used by every multi-lobe fit below.
#[inline]
fn lobe(t: f64) -> f64 {
    (-0.5 * t * t).exp()
}

/// Relative spectral power of P31 at `lambda_nm`: a Gaussian band (peak `P31_PEAK_NM`,
/// FWHM `P31_FWHM_NM`), zero outside 380–780 nm.
pub fn p31_spectrum(lambda_nm: f64) -> f64 {
    // `contains` is false for NaN, so a non-finite wavelength also yields exactly 0.
    if !(BAND_LO_NM..=BAND_HI_NM).contains(&lambda_nm) {
        return 0.0;
    }
    let sigma = P31_FWHM_NM / FWHM_TO_SIGMA;
    let t = (lambda_nm - P31_PEAK_NM) / sigma;
    lobe(t)
}

/// CIE 1931 2° colour matching functions (x̄, ȳ, z̄) at `lambda_nm`, Wyman et al. 2013 eq. 4.
pub fn cmf(lambda_nm: f64) -> [f64; 3] {
    // x̄: one narrow blue lobe, one broad lobe over the red end, one negative blue-green term.
    let t1 = (lambda_nm - 442.0) * if lambda_nm < 442.0 { 0.0624 } else { 0.0374 };
    let t2 = (lambda_nm - 599.8) * if lambda_nm < 599.8 { 0.0264 } else { 0.0323 };
    let t3 = (lambda_nm - 501.1) * if lambda_nm < 501.1 { 0.0490 } else { 0.0382 };
    let x = 0.362 * lobe(t1) + 1.056 * lobe(t2) - 0.065 * lobe(t3);

    // ȳ: the photopic luminous efficiency curve, a red shoulder plus a blue-green lobe.
    let t1 = (lambda_nm - 568.8) * if lambda_nm < 568.8 { 0.0213 } else { 0.0247 };
    let t2 = (lambda_nm - 530.9) * if lambda_nm < 530.9 { 0.0613 } else { 0.0322 };
    let y = 0.821 * lobe(t1) + 0.286 * lobe(t2);

    // z̄: essentially the blue cone response.
    let t1 = (lambda_nm - 437.0) * if lambda_nm < 437.0 { 0.0845 } else { 0.0278 };
    let t2 = (lambda_nm - 459.0) * if lambda_nm < 459.0 { 0.0385 } else { 0.0725 };
    let z = 1.217 * lobe(t1) + 0.681 * lobe(t2);

    [x, y, z]
}

/// Integrate a spectrum sampled every 1 nm starting at `lambda0_nm` → CIE XYZ.
pub fn xyz_of_spectrum(lambda0_nm: u32, spd: &[f64]) -> [f64; 3] {
    let mut xyz = [0.0_f64; 3];
    for (i, &power) in spd.iter().enumerate() {
        let c = cmf(lambda0_nm as f64 + i as f64);
        xyz[0] += power * c[0];
        xyz[1] += power * c[1];
        xyz[2] += power * c[2];
    }
    xyz
}

/// Chromaticity `(x, y)` and luminance `Y` of a spectrum sampled every 1 nm from `lambda0_nm`.
pub fn xy_of_spectrum(lambda0_nm: u32, spd: &[f64]) -> (Xy, f64) {
    let [x, y, z] = xyz_of_spectrum(lambda0_nm, spd);
    let sum = x + y + z;
    // `!(sum > 0)` also rejects NaN: an all-zero (or non-finite) spectrum has no chromaticity.
    if !(sum > 0.0) {
        return (Xy { x: 0.0, y: 0.0 }, 0.0);
    }
    (
        Xy {
            x: x / sum,
            y: y / sum,
        },
        y,
    )
}

/// Linear sRGB (IEC 61966-2-1 primaries, D65 white) of a colour with chromaticity `xy` at
/// unit luminance (Y = 1). May exceed [0, 1] for out-of-gamut colours; not normalised.
pub fn linear_srgb(xy: Xy) -> [f64; 3] {
    // Chromaticity → XYZ at unit luminance; y ≤ 0 (and NaN) carries no colour.
    if !(xy.y > 0.0) {
        return [0.0; 3];
    }
    let x = xy.x / xy.y;
    let y = 1.0;
    let z = (1.0 - xy.x - xy.y) / xy.y;

    // IEC 61966-2-1 XYZ → linear sRGB matrix (D65 white point).
    [
        3.2404542 * x - 1.5371385 * y - 0.4985314 * z,
        -0.9692660 * x + 1.8760108 * y + 0.0415560 * z,
        0.0556434 * x - 0.2040259 * y + 1.0572252 * z,
    ]
}

/// sRGB opto-electronic transfer (IEC 61966-2-1): linear → encoded, clamped to [0, 1].
///
/// The power segment uses [`crate::detmath::pow`] rather than `f64::powf`: the 8-bit
/// lookup table built from this function must be byte-identical across the Linux and
/// Windows builds the repo gates on (issue #46), and libm `pow` may differ by an ulp.
pub fn srgb_encode(v: f64) -> f64 {
    // NaN has no meaningful encoding; map it to 0 so the transfer stays total.
    let v = if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) };
    if v <= 0.0031308 {
        // Linear toe, continuous with the power segment at 0.0031308 → 0.04045.
        12.92 * v
    } else {
        1.055 * crate::detmath::pow(v, 1.0 / 2.4) - 0.055
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(actual: f64, expected: f64, tol: f64) -> bool {
        (actual - expected).abs() <= tol
    }

    /// The band is a unit-height Gaussian centred on `P31_PEAK_NM` with the stated FWHM.
    #[test]
    fn phosphor_p31_band_shape() {
        assert!(approx(p31_spectrum(P31_PEAK_NM), 1.0, 1e-12));
        for d in [-50.0_f64, 50.0] {
            let half = p31_spectrum(P31_PEAK_NM + d);
            assert!(approx(half, 0.5, 1e-12), "half power at {d} nm: {half}");
        }
        // Symmetric about the peak, positive, and monotonically falling away from it.
        let mut prev = 1.0;
        for i in 1..=100 {
            let lo = p31_spectrum(P31_PEAK_NM - f64::from(i));
            let hi = p31_spectrum(P31_PEAK_NM + f64::from(i));
            assert!(approx(lo, hi, 1e-15));
            assert!(lo > 0.0 && lo <= prev);
            prev = lo;
        }
    }

    /// Exactly zero outside 380–780 nm, no NaN for non-finite input.
    #[test]
    fn phosphor_p31_band_is_zero_outside_visible() {
        assert_eq!(p31_spectrum(0.0), 0.0);
        assert_eq!(p31_spectrum(379.999), 0.0);
        assert!(p31_spectrum(380.0) > 0.0);
        assert!(p31_spectrum(780.0) > 0.0);
        assert_eq!(p31_spectrum(780.001), 0.0);
        assert_eq!(p31_spectrum(2000.0), 0.0);
        assert_eq!(p31_spectrum(-100.0), 0.0);
        assert_eq!(p31_spectrum(f64::NAN), 0.0);
        assert_eq!(p31_spectrum(f64::INFINITY), 0.0);
    }

    /// Wyman/Sloan/Shirley 2013 eq. 4 against the standard-table anchors.
    #[test]
    fn phosphor_cmf_anchors() {
        let anchors = [
            (445.0, [0.3585, 0.0254, 1.7762]),
            (555.0, [0.5169, 0.9979, 0.0056]),
            (600.0, [1.0559, 0.6341, 0.0]),
            (700.0, [0.0056, 0.0043, 0.0]),
        ];
        for (lambda, expected) in anchors {
            let got = cmf(lambda);
            for (i, want) in expected.iter().enumerate() {
                assert!(
                    approx(got[i], *want, 0.01),
                    "cmf({lambda})[{i}] = {} want {want}",
                    got[i]
                );
            }
        }
        // The fit is non-negative and non-finite input does not produce NaN.
        for i in 380..=780 {
            let c = cmf(f64::from(i));
            assert!(
                c.iter().all(|v| v.is_finite() && *v >= 0.0),
                "cmf({i}) = {c:?}"
            );
        }
    }

    /// Integrating a spectrum is a plain Riemann sum of the CMFs.
    #[test]
    fn phosphor_xyz_of_spectrum_matches_cmf() {
        assert_eq!(xyz_of_spectrum(380, &[]), [0.0, 0.0, 0.0]);
        // A unit spike at 555 nm returns cmf(555) exactly.
        let mut spd = vec![0.0; 11];
        spd[5] = 1.0;
        let xyz = xyz_of_spectrum(550, &spd);
        let reference = cmf(555.0);
        // 550 + 5 = 555 nm.
        for i in 0..3 {
            assert!(approx(xyz[i], reference[i], 1e-15));
        }
        // Scaling the spectrum scales XYZ linearly.
        let doubled: Vec<f64> = spd.iter().map(|v| v * 2.0).collect();
        let xyz2 = xyz_of_spectrum(550, &doubled);
        for i in 0..3 {
            assert!(approx(xyz2[i], 2.0 * xyz[i], 1e-15));
        }
        // An all-zero spectrum carries neither chromaticity nor luminance.
        let (xy, y) = xy_of_spectrum(380, &[0.0; 401]);
        assert_eq!((xy, y), (Xy { x: 0.0, y: 0.0 }, 0.0));
    }

    /// The modelled P31 band must land on the measured P31 chromaticity.
    #[test]
    fn phosphor_chromaticity_matches_measured_p31() {
        let spd: Vec<f64> = (380..=780).map(|l| p31_spectrum(f64::from(l))).collect();
        let (xy, luminance) = xy_of_spectrum(380, &spd);

        assert!(luminance > 0.0);
        assert!(
            (xy.x - P31_XY.x).abs() <= 0.015,
            "x = {} vs {} (Δ = {})",
            xy.x,
            P31_XY.x,
            xy.x - P31_XY.x
        );
        assert!(
            (xy.y - P31_XY.y).abs() <= 0.015,
            "y = {} vs {} (Δ = {})",
            xy.y,
            P31_XY.y,
            xy.y - P31_XY.y
        );
        // The band model sits on the green locus: x < y, and it is a green, not a yellow.
        assert!(xy.x < xy.y);
        // Documented recomputation (docs/crt-display.md): (0.2775, 0.5151).
        assert!(approx(xy.x, 0.2775, 1e-3), "x = {}", xy.x);
        assert!(approx(xy.y, 0.5151, 1e-3), "y = {}", xy.y);
    }

    /// IEC 61966-2-1 D65 matrix at unit luminance, plus the normalised and degenerate cases.
    #[test]
    fn phosphor_linear_srgb_p31() {
        let rgb = linear_srgb(P31_XY);
        let expected = [0.0642, 1.3574, 0.2162];
        for i in 0..3 {
            assert!(
                approx(rgb[i], expected[i], 1e-3),
                "linear_srgb(P31_XY)[{i}] = {} want {}",
                rgb[i],
                expected[i]
            );
        }

        // Normalising to the brightest channel gives the compositing weight (0.0473, 1, 0.1593).
        let peak = rgb.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        assert!(peak > 0.0);
        let norm = [rgb[0] / peak, rgb[1] / peak, rgb[2] / peak];
        let want = [0.0473, 1.0, 0.1593];
        for i in 0..3 {
            assert!(
                approx(norm[i], want[i], 1e-3),
                "normalised[{i}] = {}",
                norm[i]
            );
        }

        // Degenerate chromaticities carry no colour and must not divide by zero.
        assert_eq!(linear_srgb(Xy { x: 0.3, y: 0.0 }), [0.0, 0.0, 0.0]);
        assert_eq!(linear_srgb(Xy { x: 0.3, y: -0.1 }), [0.0, 0.0, 0.0]);
        assert_eq!(
            linear_srgb(Xy {
                x: 0.3,
                y: f64::NAN
            }),
            [0.0, 0.0, 0.0]
        );

        // D65 white at unit luminance is neutral.
        let white = linear_srgb(Xy {
            x: 0.3127,
            y: 0.3290,
        });
        assert!(
            white.iter().all(|v| approx(*v, 1.0, 2e-3)),
            "white = {white:?}"
        );
    }

    /// The sRGB opto-electronic transfer at its published anchors.
    #[test]
    fn phosphor_srgb_encode_anchors() {
        assert!(approx(srgb_encode(0.0), 0.0, 1e-12));
        assert!(approx(srgb_encode(1.0), 1.0, 1e-4));
        assert!(approx(srgb_encode(0.0031308), 0.04045, 1e-4));
        assert!(approx(srgb_encode(0.5), 0.7354, 1e-4));
        // Continuity across the toe/curve junction.
        let lo = srgb_encode(0.0031308 - 1e-9);
        let hi = srgb_encode(0.0031308 + 1e-9);
        assert!((lo - hi).abs() <= 1e-7);
        // Monotonic.
        let mut prev = 0.0;
        for i in 0..=1000 {
            let v = f64::from(i) / 1000.0;
            let e = srgb_encode(v);
            assert!(e >= prev, "not monotonic at {v}");
            prev = e;
        }
    }

    /// Out-of-range inputs clamp; NaN never escapes.
    #[test]
    fn phosphor_srgb_encode_clamps() {
        assert_eq!(srgb_encode(-10.0), 0.0);
        assert_eq!(srgb_encode(-1e-9), 0.0);
        assert_eq!(srgb_encode(-0.0), 0.0);
        assert!(approx(srgb_encode(2.0), 1.0, 1e-12));
        assert!(approx(srgb_encode(1e9), 1.0, 1e-12));

        for i in -100..=200 {
            let v = f64::from(i) / 100.0;
            let e = srgb_encode(v);
            assert!(e.is_finite(), "srgb_encode({v}) = {e}");
            assert!((0.0..=1.0).contains(&e), "srgb_encode({v}) = {e}");
        }
        assert_eq!(srgb_encode(f64::NAN), 0.0);
    }

    /// The "oscilloscope green" the CRT look renders: the measured P31 colour at unit
    /// luminance, normalised to the brightest channel, 8-bit sRGB encoded.
    #[test]
    fn phosphor_encoded_p31_colour() {
        let rgb = linear_srgb(P31_XY);
        let peak = rgb.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let encoded: Vec<u8> = rgb
            .iter()
            .map(|v| (srgb_encode(v / peak) * 255.0).round() as u8)
            .collect();

        let want = [61_u8, 255, 111];
        for i in 0..3 {
            assert!(
                encoded[i].abs_diff(want[i]) <= 2,
                "encoded[{i}] = {} want {} (full: {encoded:?})",
                encoded[i],
                want[i]
            );
        }

        // The modelled band, rendered the same way, is the same green family: not a yellow
        // (R stays the dark channel), not a cyan (B below G), and the green channel clips.
        let spd: Vec<f64> = (380..=780).map(|l| p31_spectrum(f64::from(l))).collect();
        let (xy, _) = xy_of_spectrum(380, &spd);
        let band = linear_srgb(xy);
        let peak = band.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let band: Vec<u8> = band
            .iter()
            .map(|v| (srgb_encode(v / peak) * 255.0).round() as u8)
            .collect();
        assert_eq!(band[1], 255, "band green should clip: {band:?}");
        assert!(band[0] < band[2] && band[2] < band[1], "band hue: {band:?}");
    }
}
