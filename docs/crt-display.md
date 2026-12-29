# The photoreal CRT display (`owb-sim::crt`)

The simulator's second rendering mode: not a debug raster of the defect model but a picture of
what the tube looks like — P31 green trace with a bright core and halation on dark glass, an
internal 10 × 8 graticule, vignetting, rounded corners, a gently curved faceplate.
The grayscale "oracle" raster (`ScopeSim::render`, the self-test target) is unchanged and
remains the acceptance reference; the CRT look sits on the *same* linear beam-energy buffer
(`Beam::energy()`), so it inherits the physics of the energy deposit (brightness ∝ 1/speed,
blanking via `z`, phosphor decay).

## Sources (every number)

| quantity | value | source |
|---|---|---|
| P31 (GH) chromaticity | x = 0.287, y = 0.521 | Phosphor Technology Ltd, *CRT phosphors* data table: `P31-GH · GL29/N-C1 · ZnS:Cu · 0.287 · 0.521` |
| P31 emission band | centred 520 nm, "yellowish-green" | Wolf & Deubel (1997), *P31 phosphor persistence at photopic mean luminance level*, Spatial Vision 10(4):323–33 (PMID 9176941): emission centred at 520 nm (fluorescence and phosphorescence alike); EIA label via TekWiki |
| P31 persistence | 10 % in 0.01–1 ms (medium-short), fast decay + long tail | TekWiki *Phosphor* (Bunker-of-doom CRT phosphor table: `P31 GH … medium short 0.01–1 ms`, "exponential decay"; Wolf & Deubel: 1.4 % residual 50 ms after offset; "sharp impulse followed by a long tail") |
| CIE 1931 2° CMFs | analytic multi-lobe fit | Wyman, Sloan & Shirley (2013), JCGT 2(2) eq. 4 / Listing 1 |
| sRGB | IEC 61966-2-1 transfer + D65 matrix | standard |
| graticule | 10 horizontal × 8 vertical divisions, 0.2 div centre-axis ticks | standard analog-scope graticule (8 × 10 div) |

## Model

1. **Emission colour.** The phosphor is a single chromaticity; its spectrum is modelled as a
   Gaussian band (peak 530 nm, FWHM 100 nm) which reproduces the measured P31 chromaticity to
   Δxy ≈ 0.01 (self-test in `phosphor.rs`). Chromaticity → linear sRGB at unit luminance:
   `(0.0642, 1.3574, 0.2162)` → normalised `(0.0473, 1.0000, 0.1593)` → sRGB-encoded
   `(0.2408, 1.0, 0.4357)` = 8-bit `(61, 255, 111)`.
2. **Luminance and tone map.** `L = energy · exposure`, `t = 1 − exp(−L)` — a soft shoulder
   (the tube/camera saturates gently).
3. **Halation.** Two extra Gaussian blurs of the linear luminance added back: a tight bloom
   (σ ≈ 0.35 % of the screen, 35 % of the light) and a wide halo (σ ≈ 2 %, 6 %), the latter
   computed at 1/8 resolution. This is light spreading in the glass/phosphor layer and the eye's
   point-spread — the reason a real trace glows rather than being a 1-px line.
4. **Highlight desaturation.** Hot pixels lean toward white
   (`mix(chroma, white, desat·t²)`) — the cone/photo response that makes a bright trace look
   white-cored.
5. **Graticule.** Additive, same hue, dim (`line_gain 0.10`): 10 vertical + 8 horizontal
   divisions inside `x ∈ [−1,1], y ∈ [−0.8,0.8]`, 0.2-division tick marks on the centre axes,
   ~1 px lines with distance-based AA.
6. **Vignette / corners.** `1 − 0.25·(x²+y²)/2`; rounded-rectangle mask (r = 4 % of half-width).
7. **Faceplate curvature.** Barrel warp `s = 1 + 0.015·r²` applied to the whole composite
   (glass, not beam), bilinear; outside → background.
8. **Glass reflection.** A flat +0.004 linear veil — the tube is never pure black.
9. **sRGB encode** per channel.

## Phosphor timing (in `Beam`)

`Beam::set_slow_decay(frac, tau)` splits the deposit: `1−frac` decays with the fast τ (0.15 ms
default) and `frac` with the slow tail (50 ms, 4 %). A frame at 60 fps therefore shows the
current sweep plus a faint ghost (~14 % steady-state) of the previous ones — the P31 afterglow
that vision-research papers argue about (Westheimer 1993; Groner et al. 1993: residual visible
for hundreds of ms at low luminance).

## Look version

The look is code, not document data: `CrtLook` holds the model above and a `.osc`/`.owb`
carries only `look.exposure / bloom / halo / persistence / kind` plus `profile.kind`. Any change
to the model — or to the scan allocation that sets a corner's dwell (#44) — moves existing
renders, so it bumps the **look version** recorded with the golden manifest (`tests/README.md`)
and regenerates the goldens in the same reviewed diff; `docs/calibration.md` is re-stated when a
source number or a tolerance moves. The look version is not written into the document.

Known model limits, accepted until the look version is bumped for them: the spot is a fixed
Gaussian (no beam-current widening), the P31 tail is a fixed two-exponential, and hot pixels lean
white through a post-tone-map chroma mix rather than a per-channel shoulder in linear light
(#51).

## What this is not

Not a calibrated radiometric simulation of a specific tube: the emission band is modelled (only
the chromaticity is measured), the spot is Gaussian, halation is two Gaussians, curvature is a
single barrel term, and there is no electrical noise in the CRT look beyond the analog chain.
Every parameter not in the table above is an engineering choice documented in `crt.rs`.
