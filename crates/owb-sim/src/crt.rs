//! The photoreal CRT screen: phosphor colour, beam bloom and halation, graticule, glass.
//!
//! `CrtLook::render` turns a linear beam-energy buffer (res × res, `f64`, from `Beam`) into
//! an 8-bit RGB image that reads as a photograph of an analog oscilloscope tube: P31 green
//! trace, bright core with halation, an internal 10 × 8 division graticule, vignetting and a
//! gently curved faceplate.
//!
//! Sources for every number are in `docs/crt-display.md`: P31 chromaticity from the Phosphor
//! Technology CRT table (0.287, 0.521), the emission band from Wolf & Deubel (1996), sRGB from
//! IEC 61966-2-1. The phosphor decay constants (`phosphor_tau_ms`, `slow_frac`, `slow_tau_ms`)
//! are consumed by [`crate::Beam`], not by [`CrtLook::render`]; they live here so the look owns
//! the whole tube.
//!
//! Everything not named in a source is an engineering choice, documented at the field.
//!
//! ## Pipeline
//!
//! 1. linear luminance `L = energy · exposure`, sanitised (non-finite / negative → 0);
//! 2. bloom (tight) and halation (wide, on a ÷8 grid) blurred in linear light and added back;
//! 3. soft shoulder `t = 1 − e^{−L}`, chroma `c` from the phosphor chromaticity, hot pixels
//! desaturate toward white by `highlight_desat · t²`;
//! 4. graticule drawn analytically with distance-based AA in faceplate coordinates;
//! 5. barrel warp of the picture (trace + graticule) — the glass, not the beam;
//! 6. vignette, glass veil, rounded-corner mask — the tube mask, fixed in screen space;
//! 7. sRGB encode.
//!
//! Steps 4–6 sample the *warped* coordinate, so the graticule is anti-aliased at the resampled
//! position rather than blurred by a second bilinear pass; the trace is resampled bilinearly.
//!
//! ## Plane precision
//!
//! The luminance plane is `f32` (`res² + 1` samples: the sentinel index `res²` holds 0.0). The
//! composite gathers four samples per output pixel and the tone map sweeps every pixel, so the
//! plane's width dominates both stages' memory traffic; f32 halves it (8 MB → 4 MB at 1024²)
//! and costs ~1e-7 relative error, far under the 1 LSB sRGB quantum. The tone map's
//! `1 − e^{−L}` is read from a 65 536-step table and interpolated in f32 (see `tonemap_in`): the
//! table's error is ≤ 1e-7 in linear light — under 3e-5 of one 8-bit sRGB step, and below the
//! f32 write it replaces — where evaluating the exponential directly in f32 would lose the
//! small-`L` values to cancellation against 1.0. The ÷8 halation plane stays f64.

use std::sync::{Arc, Barrier};

use crate::phosphor::{linear_srgb, srgb_encode, Xy, P31_XY};

/// Default energy → luminance scale, calibrated so a 1600-sample unit circle (energy 1.0 per
/// sample, ~1 px wide) peaks at 225–250/255 with < 1 % clipped pixels; measured value and the
/// render time are in `tasks/results/sim-crt.md`.
const DEFAULT_EXPOSURE: f64 = 3.6;

/// Upper bound on the scoped worker threads this module spawns.
///
/// Every split here is an independent row range of one plane, so the count is bounded by the
/// host, not by the algorithm. The old code hard-capped every split at 4 (the GUI host's
/// thread count when the row bands landed); that halves an 8-core the reference Windows laptop's throughput for the
/// composite and the tone map. 8 keeps each band above a few thousand pixels at the
/// resolutions the GUI runs (256²…1024²) so the spawn cost stays noise, and it still
/// covers 4-, 8- and 12-thread hosts without oversubscribing the shared memory bus.
const MAX_WORKERS: usize = 8;

/// Worker count for a row-banded pass over `rows` rows of a plane.
///
/// [`WORKERS`] capped at [`MAX_WORKERS`], and 1 below `min_rows` — under that the plane is
/// smaller than the spawn overhead, so the pass runs inline. `min_rows` is the per-pass
/// threshold each call site had before (64/96/128/192 rows).
fn workers_for(rows: usize, min_rows: usize) -> usize {
    if rows >= min_rows {
        *WORKERS
    } else {
        1
    }
}

/// `available_parallelism()` capped at [`MAX_WORKERS`], resolved once.
///
/// The parallel band count a plane uses is a property of the host, but a frame asks for it
/// 6–7 times (one per banded pass) and on Linux the query allocates a few blocks each time
/// (issue #51: ~20 blocks per frame of allocator traffic for a constant). One `LazyLock` read
/// costs a load plus an acquire.
static WORKERS: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(MAX_WORKERS)
});

/// One-pixel line half-width used by the graticule AA (box filter of a 1 px line).
const LINE_HALF_W_PX: f64 = 0.5;

/// Half-length of a graticule tick mark, in frame units (0.1 division = 0.02, i.e. ±0.01).
const TICK_HALF: f64 = 0.01;

/// Internal graticule of an analog scope: 10 horizontal × 8 vertical divisions, with minor
/// ticks (0.2 division = `ticks_per_div` subdivisions) on the centre axes.
#[derive(Debug, Clone, PartialEq)]
pub struct Graticule {
    pub div_x: u32,
    pub div_y: u32,
    /// Line luminance in the linear image (0 = invisible, 1 = as bright as a 1.0 trace).
    pub line_gain: f64,
    /// Subdivisions per division on the centre axes (5 → 0.2 div ticks).
    pub ticks_per_div: u32,
    pub show_ticks: bool,
}

impl Default for Graticule {
    fn default() -> Self {
        // Standard analog-scope graticule: 8 × 10 divisions. `line_gain` 0.10 puts a division
        // line at ~10 % of a nominal trace so it reads as etched, not as signal (engineering
        // choice: the etched graticule of a real tube sits well below the trace).
        Self {
            div_x: 10,
            div_y: 8,
            line_gain: 0.10,
            ticks_per_div: 5,
            show_ticks: true,
        }
    }
}

/// The complete look of the tube, plus the phosphor time constants the beam needs.
#[derive(Debug, Clone, PartialEq)]
pub struct CrtLook {
    pub res: u32,
    /// Emission chromaticity (default: P31).
    pub phosphor: Xy,
    /// Beam spot σ in screen half-widths (0.0015 ≈ 1.5 px at 1024).
    pub spot_sigma: f64,
    /// Fast phosphor decay time constant, ms.
    pub phosphor_tau_ms: f64,
    /// Fraction of the deposited energy that sits on the slow tail.
    pub slow_frac: f64,
    /// Slow tail time constant, ms.
    pub slow_tau_ms: f64,
    /// Sub-steps per frame (deposition/decay interleaved).
    pub substeps: u32,
    /// Energy → luminance scale before the tone map.
    pub exposure: f64,
    /// Tight bloom: fraction of the trace luminance blurred at `bloom_sigma`.
    pub bloom: f64,
    /// Tight bloom σ in screen half-widths.
    pub bloom_sigma: f64,
    /// Wide halation: fraction blurred at `halo_sigma`.
    pub halo: f64,
    /// Wide halation σ in screen half-widths.
    pub halo_sigma: f64,
    /// How far hot pixels desaturate toward white (0 = pure chroma, 1 = white).
    pub highlight_desat: f64,
    /// Edge darkening (0 = none, 1 = corners black).
    pub vignette: f64,
    /// Barrel distortion coefficient of the faceplate (0 = flat).
    pub curvature: f64,
    /// Corner rounding radius as a fraction of the half-width (0 = square).
    pub corner_radius: f64,
    /// Ambient light reflected off the glass (adds a faint grey-green veil).
    pub glass: f64,
    pub graticule: Option<Graticule>,
}

impl Default for CrtLook {
    fn default() -> Self {
        Self {
            res: 1024,
            phosphor: P31_XY,
            // 0.0015 of the screen ≈ 1.5 px at 1024: a focused analog beam with a bright core.
            spot_sigma: 0.0015,
            // P31 decays to 10 % in 0.01–1 ms (EIA table via TekWiki; Wolf & Deubel 1996 give
            // τ ≈ 0.065 ms at the fast end, 0.43 ms at the slow end): 0.15 ms is the mid.
            phosphor_tau_ms: 0.15,
            // 4 % of the deposit on a 50 ms tail: Wolf & Deubel measured 1.4 % residual 50 ms
            // after offset, which a 4 % amplitude at τ = 50 ms reproduces.
            slow_frac: 0.04,
            slow_tau_ms: 50.0,
            substeps: 1,
            exposure: DEFAULT_EXPOSURE,
            // Halation: ~35 % of the light in a tight σ = 0.35 %-of-screen bloom, ~6 % in a
            // wide σ = 2 % halo — the glass/phosphor point-spread plus the eye's
            // (engineering choice, tuned against scope photographs; docs/crt-display.md §3).
            bloom: 0.35,
            bloom_sigma: 0.0035,
            halo: 0.06,
            halo_sigma: 0.02,
            // Hot cores go white: the cone/photo response that makes a bright trace look
            // white-cored on film (engineering choice).
            highlight_desat: 0.35,
            // `1 − 0.25·r²/2` at the corners (engineering choice).
            vignette: 0.25,
            // Faceplate bulges ~3 % at the corner (engineering choice).
            curvature: 0.015,
            // 4 % of the half-width ≈ 20 px rounding at 1024.
            corner_radius: 0.04,
            // Ambient light on the glass: 0.004 linear ≈ 13/255 in sRGB, so the tube is never
            // pure black (engineering choice).
            glass: 0.004,
            graticule: Some(Graticule::default()),
        }
    }
}

impl CrtLook {
    /// Composite a linear beam-energy buffer (len `res*res`) into an RGB8 image
    /// (len `3*res*res`, row-major, top row first).
    ///
    /// Builds the look's per-pixel tables ([`CrtTables`]) and calls [`CrtLook::render_with`].
    /// Callers that render many frames with one look (the simulator, `owb view`, the GUI)
    /// should build the tables once and keep them.
    pub fn render(&self, energy: &[f64]) -> Vec<u8> {
        let tables = CrtTables::build(self);
        self.render_with(&tables, energy)
    }

    /// Like [`CrtLook::render`], reusing per-pixel tables built for the same look geometry
    /// (resolution, curvature, vignette, corner radius, graticule — see [`CrtTables::matches`]).
    /// Tables that do not match `self` are rebuilt defensively.
    ///
    /// This is the one-shot form: it returns a fresh `Vec<u8>` and borrows the calling
    /// thread's [`CrtScratch`] (a thread-local, so repeated calls reuse their planes). A frame
    /// loop that owns its output buffer should call [`CrtLook::render_with_into`] instead.
    pub fn render_with(&self, tables: &CrtTables, energy: &[f64]) -> Vec<u8> {
        let mut out = Vec::new();
        SCRATCH.with_borrow_mut(|scratch| {
            self.render_with_into(tables, energy, &mut out, scratch);
        });
        out
    }

    /// [`CrtLook::render_with`] into a caller-owned buffer, reusing the planes in `scratch`.
    ///
    /// `out` is resized to `3·res·res` and fully overwritten (every output pixel is written);
    /// `scratch` holds the f32 luminance plane, the bloom pair, the ÷8 halation trio and the two
    /// Gaussian kernels, sized once per resolution. Byte-identical to
    /// [`CrtLook::render_with`], and once the scratch matches the resolution a frame allocates
    /// nothing but the banded workers themselves (issue #56: **one** `thread::scope` per frame,
    /// not one per banded pass — the per-band packet allocations are what is left of a frame).
    pub fn render_with_into(
        &self,
        tables: &CrtTables,
        energy: &[f64],
        out: &mut Vec<u8>,
        scratch: &mut CrtScratch,
    ) {
        let res = self.res.max(1) as usize;
        let n = res * res;
        out.resize(3 * n, 0);
        if !tables.matches(self) {
            // Tables built for another resolution or look geometry: rebuild defensively.
            let fresh = CrtTables::build(self);
            return self.render_with_into(&fresh, energy, out, scratch);
        }
        scratch.prepare(res);
        // A wrong-length buffer is a caller bug, not a reason to panic: render the background.
        let valid = energy.len() == n;

        let exposure = sane(self.exposure, DEFAULT_EXPOSURE);
        let bloom = sane(self.bloom, 0.0);
        let bloom_sigma = sane(self.bloom_sigma, 0.0);
        let halo = sane(self.halo, 0.0);
        let halo_sigma = sane(self.halo_sigma, 0.0);
        let glass = sane(self.glass, 0.0);
        let desat_gain = sane(self.highlight_desat, 0.0).clamp(0.0, 1.0);
        let chroma = self.chroma();

        // 1 — luminance. One extra element is a permanent zero sentinel: the tables point
        // pixels outside the faceplate at it, so they sample 0 without a branch. The plane is
        // the scratch's, so every sample is written here (the tone map would keep a stale
        // value otherwise).
        //
        // f32 plane: the composite gathers 4 samples per output pixel and the tone map sweeps
        // the whole plane, so the plane's width is the dominant traffic of both stages (8 MB →
        // 4 MB at 1024²). The f32 rounding of `energy · exposure` is ~1e-7 relative — far
        // below the 1 LSB sRGB quantum everywhere (see `tasks/results/crt-f32-lum.md`).
        //
        // This fill is the one serial stage: it is a single streaming pass over the energy
        // buffer, and every banded stage below reads the plane it produces.
        {
            let lum = &mut scratch.lum[..=n];
            lum[n] = 0.0;
            if valid {
                for (dst, &e) in lum[..n].iter_mut().zip(energy.iter()) {
                    *dst = if e.is_finite() {
                        (e.max(0.0) * exposure) as f32
                    } else {
                        0.0
                    };
                }
            } else {
                for dst in lum[..n].iter_mut() {
                    *dst = 0.0;
                }
            }
        }

        // 2 — spread geometry and the two Gaussian kernels, sized **in place** in the scratch
        // (issue #56: `bloom_add_f32` built a `Vec` for the bloom kernel and `blur_separable`
        // one for the halation kernel every frame).
        //
        // Bloom: f32 on a ÷2 grid when the blur is band-limited there (σ ≥ 2.5 px), ÷1
        // otherwise — see `bloom_grid_factor`. The ÷8 halation plane and its blur stay f64: the
        // box average of 64 f32 samples and the wide kernel are where its own error would show,
        // and the plane is 64× smaller.
        let bloom_px = bloom_sigma * res as f64;
        let bloom_on = bloom > 0.0 && bloom_sigma > 0.0;
        let f = bloom_grid_factor(bloom_px);
        let m = res.div_ceil(f);
        let kr_bloom = if bloom_on {
            scratch.bloom_a.resize(m * m, 0.0);
            scratch.bloom_b.resize(m * m, 0.0);
            fill_bloom_kernel(&mut scratch.bloom_k, bloom_px, f, m)
        } else {
            0
        };
        let m8 = res.div_ceil(8).max(1);
        let halo_on = halo > 0.0 && halo_sigma > 0.0;
        let kr_halo = if halo_on {
            fill_halo_kernel(&mut scratch.halo_k, halo_sigma * m8 as f64, m8)
        } else {
            0
        };

        // 3..7 — the banded stages (bloom → halation → tone map → composite, the pre-#56 order).
        // Rows are independent in every one of them, so they all take the same row-band split and
        // run inside **one** scope: the parent thread takes the first band and `threads - 1`
        // spawned threads take the rest, with a `Barrier` between the stages that hand a plane
        // from one to the next. The band partitioning is the one the per-pass scopes used
        // (`rows.div_ceil(threads)` rows per band, in order), and no stage reduces across bands,
        // so the bytes are the per-row arithmetic's — unchanged.
        let threads = workers_for(res, 192);
        let barrier = scratch.barrier(threads);
        let CrtScratch {
            lum,
            bloom_a,
            bloom_b,
            halo_small,
            halo_tmp,
            halo_blur,
            bloom_k,
            halo_k,
            ..
        } = scratch;
        let k_bloom: &[f32] = bloom_k;
        let k_halo: &[f64] = halo_k;
        let bands = Bands {
            tables,
            tm: tonemap_lut(),
            chroma,
            glass,
            desat_gain,
            res,
            m,
            m8,
            f,
            bloom_on,
            halo_on,
            bloom_gain: bloom as f32,
            halo_gain: halo,
            k_bloom,
            kr_bloom,
            k_halo,
            kr_halo,
            lum: PlanePtr::new(lum),
            bloom_a: PlanePtr::new(bloom_a),
            bloom_b: PlanePtr::new(bloom_b),
            halo_small: PlanePtr::new(halo_small),
            halo_tmp: PlanePtr::new(halo_tmp),
            halo_blur: PlanePtr::new(halo_blur),
            out: PlanePtr::new(out),
        };
        if threads <= 1 {
            bands.run(0, 1, &barrier);
        } else {
            std::thread::scope(|scope| {
                for t in 1..threads {
                    let bar = Arc::clone(&barrier);
                    let bands = &bands;
                    scope.spawn(move || bands.run(t, threads, &bar));
                }
                bands.run(0, threads, &barrier);
            });
        }
    }

    /// Phosphor linear-sRGB chroma normalised so its largest channel is 1.
    fn chroma(&self) -> [f64; 3] {
        let lin = linear_srgb(self.phosphor);
        let mut m = 0.0f64;
        for &c in lin.iter() {
            if c.is_finite() && c > m {
                m = c;
            }
        }
        if !(m > 0.0) {
            return [1.0, 1.0, 1.0];
        }
        let mut c = [0.0; 3];
        for (dst, &v) in c.iter_mut().zip(lin.iter()) {
            *dst = if v.is_finite() { (v / m).max(0.0) } else { 0.0 };
        }
        c
    }
}

/// Look-constant per-pixel composite tables: barrel-warp gather (indices + bilinear weights),
/// graticule luminance and the tube mask — one `CrtPix` per output pixel.
///
/// Every entry depends only on the look's geometry (resolution, curvature, vignette, corner
/// radius, graticule, and the two blur sigmas that pick the gather grid) — never on the frame —
/// so the tables are built once per look (row bands in parallel) and reused by every
/// [`CrtLook::render_with`] call. Pixels outside the faceplate gather the zero sentinel
/// (`i00 = res²`), so the per-frame composite needs no `inside` branch.
#[derive(Debug, Clone)]
pub struct CrtTables {
    res: usize,
    curvature: f64,
    vignette: f64,
    corner_radius: f64,
    graticule: Option<Graticule>,
    /// The blur sigmas the gather grids were built under (issue #75), sanitised exactly as
    /// [`CrtLook::render_with_into`] reads them: the ÷2 bloom taps and the ÷8 halation taps are
    /// fixed grid factors, so a σ wide enough to move either grid (`bloom_grid_factor`) needs its
    /// own tables.
    bloom_sigma: f64,
    halo_sigma: f64,
    pixels: Vec<CrtPix>,
    /// Bilinear taps of the ÷2 bloom upsample (only used when the bloom grid is ÷2).
    bloom2: Vec<GridTap>,
    /// Bilinear taps of the ÷8 halation upsample.
    halo: Vec<GridTap>,
}

/// One axis of a grid upsample: source indices on either side and the f32 weight.
/// Precomputed once per resolution in [`CrtTables`] so the per-frame upsample loops do no
/// floating-point division or `floor`.
#[derive(Debug, Clone, Copy)]
struct GridTap {
    i0: u32,
    i1: u32,
    t: f32,
}

/// `s = ((p + 0.5) / f) - 0.5` clamped to `[0, m-1]`, floored in f32 like the original loop.
fn grid_taps(res: usize, m: usize, f: usize) -> Vec<GridTap> {
    let last = m.saturating_sub(1) as f64;
    let ff = f as f64;
    let m_max = m.saturating_sub(1);
    (0..res)
        .map(|p| {
            let s = ((((p as f64 + 0.5) / ff) - 0.5).clamp(0.0, last)) as f32;
            let i0 = (s.floor() as usize).min(m_max);
            let i1 = (i0 + 1).min(m_max);
            GridTap {
                i0: i0 as u32,
                i1: i1 as u32,
                t: s - i0 as f32,
            }
        })
        .collect()
}

/// Bits 30/31 of [`CrtPix::raw`]: the right / bottom neighbour is a distinct pixel (else it
/// clamps to the same column / row). The low 30 bits hold the flat gather index (or the zero
/// sentinel `res*res` outside the faceplate).
const PIX_DX: u32 = 1 << 30;
const PIX_DY: u32 = 1 << 31;
const PIX_IDX_MASK: u32 = PIX_DX - 1;

/// One output pixel's frame-independent composite inputs, packed into 20 bytes (was 40):
/// indices + flags in one `u32`, weights / graticule / veil as f32. The composite already
/// gathered in f32 and cast tx/ty to f32, so this does not change the arithmetic; the
/// halved table footprint cuts both `CrtTables::build` stores and the per-frame table
/// stream (20 MB instead of 40 MB at 1024²).
#[derive(Debug, Clone, Copy)]
struct CrtPix {
    /// Low 30 bits: flat index of the gather's top-left sample (`res*res` = zero sentinel
    /// outside the faceplate). Bit 30: dx, bit 31: dy.
    raw: u32,
    tx: f32,
    ty: f32,
    /// Graticule luminance at the warped point (0 outside the faceplate).
    g: f32,
    /// Tube mask in screen space: vignette · rounded rectangle.
    veil: f32,
}

impl CrtTables {
    /// Build the tables for `look` at resolution `look.res.max(1)`.
    pub fn build(look: &CrtLook) -> Self {
        let res = look.res.max(1) as usize;
        let n = res * res;
        let denom = (res - 1).max(1) as f64;
        let px_frame = 2.0 / denom;
        let curvature = sane(look.curvature, 0.0).clamp(0.0, 8.0);
        let vignette = sane(look.vignette, 0.0).clamp(0.0, 1.0);
        let corner_radius = sane(look.corner_radius, 0.0).clamp(0.0, 0.999);
        // The two blur sigmas only pick the *grid* the taps are built for (÷2 bloom when
        // `bloom_grid_factor` says the blur is band-limited there, ÷8 halation always), so the
        // tables carry them as part of their identity (issue #75) and `matches` rejects a look
        // whose σ would move the grid.
        let bloom_sigma = sane(look.bloom_sigma, 0.0);
        let halo_sigma = sane(look.halo_sigma, 0.0);
        let sentinel = n as u32;
        let graticule = look.graticule.as_ref();
        // Bilinear upsample taps for the two grid sizes (÷2 bloom, ÷8 halo), built once.
        let bloom2 = grid_taps(res, res.div_ceil(2).max(1), 2);
        let halo = grid_taps(res, res.div_ceil(8).max(1), 8);
        let mut pixels = vec![
            CrtPix {
                raw: sentinel,
                tx: 0.0,
                ty: 0.0,
                g: 0.0,
                veil: 0.0,
            };
            n
        ];
        let fill = |band: &mut [CrtPix], y0: usize| {
            for (local, row) in band.chunks_mut(res).enumerate() {
                let iy = y0 + local;
                let v = if res > 1 {
                    1.0 - 2.0 * iy as f64 / denom
                } else {
                    0.0
                };
                for (ix, px) in row.iter_mut().enumerate() {
                    let u = if res > 1 {
                        2.0 * ix as f64 / denom - 1.0
                    } else {
                        0.0
                    };
                    let r2 = u * u + v * v;

                    // 5 — barrel warp of the picture: the faceplate magnifies the centre, so a
                    // feature at source x appears at output x·(1 + curvature·r²). Gathering at
                    // u/s is the bilinear inverse of that scatter; a literal `u·s` gather would
                    // move features *inward*, against the acceptance criterion that an
                    // off-centre spot moves outward for curvature > 0.
                    let s = 1.0 + curvature * r2;
                    let (sx, sy) = (u / s, v / s);

                    // 6 — tube mask in screen space: vignette, glass veil, rounded corners.
                    px.veil = ((1.0 - vignette * r2 * 0.5).clamp(0.0, 1.0)
                        * rounded_rect(u, v, corner_radius, px_frame))
                        as f32;

                    // Sample the trace; outside the faceplate is the bezel (no light).
                    if !(sx >= -1.0 && sx <= 1.0 && sy >= -1.0 && sy <= 1.0) {
                        continue; // sentinel index, zero weights, zero graticule
                    }
                    // Bilinear gather of the full-res plane at frame coordinates (sx, sy);
                    // edges clamp.
                    let fx = ((sx + 1.0) * 0.5 * denom).clamp(0.0, denom);
                    let fy = ((1.0 - sy) * 0.5 * denom).clamp(0.0, denom);
                    let x0 = (fx.floor() as usize).min(res - 1);
                    let y0i = (fy.floor() as usize).min(res - 1);
                    let x1 = (x0 + 1).min(res - 1);
                    let y1 = (y0i + 1).min(res - 1);
                    let mut raw = (y0i * res + x0) as u32;
                    if x1 != x0 {
                        raw |= PIX_DX;
                    }
                    if y1 != y0i {
                        raw |= PIX_DY;
                    }
                    px.raw = raw;
                    px.tx = (fx - x0 as f64) as f32;
                    px.ty = (fy - y0i as f64) as f32;

                    // 4 — graticule, added as dim light of the same phosphor hue.
                    if let Some(gr) = graticule {
                        px.g = graticule_lum(gr, sx, sy, px_frame) as f32;
                    }
                }
            }
        };
        let workers = workers_for(res, 128);
        if workers <= 1 {
            fill(&mut pixels, 0);
        } else {
            let rows_per = res.div_ceil(workers);
            std::thread::scope(|scope| {
                for (bi, band) in pixels.chunks_mut(rows_per * res).enumerate() {
                    let y0 = bi * rows_per;
                    scope.spawn(move || fill(band, y0));
                }
            });
        }
        CrtTables {
            res,
            curvature,
            vignette,
            corner_radius,
            graticule: look.graticule.clone(),
            bloom_sigma,
            halo_sigma,
            pixels,
            bloom2,
            halo,
        }
    }

    /// Resolution the tables were built for.
    pub fn res(&self) -> usize {
        self.res
    }

    /// True when the tables were built for the same geometry as `look`: resolution, curvature,
    /// vignette, corner radius, graticule, and the two blur sigmas that select the gather grids
    /// (issue #75). Everything else — exposure, bloom/halo *amounts*, glass, highlight
    /// desaturation, phosphor — is applied per frame and does not invalidate them.
    ///
    /// The sigmas are part of the key because the grids are not: the bloom upsample is ÷2 and the
    /// halation upsample ÷8 whatever σ says, which is exactly right for the σ range the grid
    /// factors were chosen for (`bloom_grid_factor`) and wrong for a σ that crosses it. Every
    /// caller so far keeps the default σ, so keying them costs two `f64` compares and no rebuild.
    pub fn matches(&self, look: &CrtLook) -> bool {
        look.res.max(1) as usize == self.res
            && sane(look.curvature, 0.0).clamp(0.0, 8.0) == self.curvature
            && sane(look.vignette, 0.0).clamp(0.0, 1.0) == self.vignette
            && sane(look.corner_radius, 0.0).clamp(0.0, 0.999) == self.corner_radius
            && look.graticule == self.graticule
            && sane(look.bloom_sigma, 0.0) == self.bloom_sigma
            && sane(look.halo_sigma, 0.0) == self.halo_sigma
    }
}

/// One output row of the CRT composite (stages 4–7) driven by the cached tables.
///
/// The bilinear gather reads the f32 plane and runs in f32; the gathered luminance is promoted
/// once to f64 for the tone map (the hot-core desaturation squares it), the colour mix and the
/// sRGB table index, so the per-byte arithmetic is unchanged from the f64-plane version.
#[allow(clippy::too_many_arguments)]
fn composite_row_tables(
    tables: &CrtTables,
    lum: &[f32],
    res: usize,
    iy: usize,
    glass: f64,
    desat_gain: f64,
    chroma: &[f64; 3],
    out: &mut [u8],
) {
    let row = iy * res;
    for ix in 0..res {
        let p = &tables.pixels[row + ix];
        let raw = p.raw;
        let i00 = (raw & PIX_IDX_MASK) as usize;
        let dx = usize::from(raw & PIX_DX != 0);
        let dy = usize::from(raw & PIX_DY != 0);
        let i01 = i00 + dy * res;
        let i10 = i00 + dx;
        let i11 = i01 + dx;
        let tx = p.tx;
        let ty = p.ty;
        let a = lum[i00] * (1.0 - tx) + lum[i10] * tx;
        let b = lum[i01] * (1.0 - tx) + lum[i11] * tx;
        let t = (a * (1.0 - ty) + b * ty) as f64;

        let hot = (desat_gain * t * t).clamp(0.0, 1.0);
        let gc = f64::from(p.g) + glass;
        let veil = f64::from(p.veil);

        let base = 3 * ix;
        for (k, &ck) in chroma.iter().enumerate() {
            let c_hot = ck * (1.0 - hot) + hot;
            let lin = (t * c_hot + gc * ck) * veil;
            out[base + k] = srgb_byte(lin);
        }
    }
}

/// Number of steps in the tone-map table over `L ∈ [0, 32]`.
const TONEMAP_LUT_N: usize = 65536;

/// Table steps per unit of `L` (`TONEMAP_LUT_N / TONEMAP_L_MAX`): one step is 4.88e-4.
const TONEMAP_SCALE: f64 = 2048.0;

/// Upper end of the tone-map table's domain, `32`.
///
/// `1 − e^{−32} = 1 − 1.27e-14`, which is `1.0` as an f32 (and `255` after `·255` in the 8-bit
/// oracle path) and stays 1.0 for every larger `L`, so the table saturates here and [`tonemap_in`]
/// clamps instead of walking an asymptote.
const TONEMAP_L_MAX: f64 = 32.0;

/// The tone-map table: `[f32; TONEMAP_LUT_N + 1]`, one spare entry so the interpolation's
/// upper tap never needs a clamp.
pub(crate) type TonemapLut = [f32; TONEMAP_LUT_N + 1];

/// `1 − e^{−L}` at `L = i / 2048` for `i = 0..=65536`, in f32 — built once (issue #48).
///
/// The exponential is [`crate::detmath::exp`], not libm: the table must be byte-identical
/// on every platform the repo gates on (issue #46), and the pin test
/// `issue_46_tonemap_lut_is_byte_pinned` asserts its hash. Same shape as [`srgb_lut`]: one
/// 256 KB table, `LUT[i]` and `LUT[i+1]` share a cache line, so the interpolated read below
/// is one miss at worst. Hot loops hoist it and call [`tonemap_in`].
pub(crate) fn tonemap_lut() -> &'static TonemapLut {
    use std::sync::OnceLock;
    static LUT: OnceLock<Box<TonemapLut>> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = Box::new([0.0f32; TONEMAP_LUT_N + 1]);
        for (i, v) in t.iter_mut().enumerate() {
            *v = (1.0 - crate::detmath::exp(-(i as f64 / TONEMAP_SCALE))) as f32;
        }
        t
    })
}

/// The soft shoulder `t = 1 − e^{−L}` for `L ≥ 0`, through the shared tone-map table.
///
/// The single source of the tone map for both paths (issue #48): the CRT composite's
/// luminance plane ([`CrtLook::render_with`], stage 3) and the 8-bit oracle raster
/// ([`crate::Beam::tonemap_into`]). `L ≤ 0` — and NaN — map to 0; `L ≥ 32` saturates to 1.0,
/// where `1 − e^{−L}` is 1.0 in f32 anyway. Between table steps the value is interpolated
/// linearly in f32, so one pixel is a scale, a truncate, two taps and a mul-add.
///
/// `tonemap_in` is the form both call sites use: they hoist the table out of the loop
/// (`let tm = tonemap_lut();`) so a plane pays one `OnceLock` check, not one per pixel. `tonemap`
/// (test-only) is the same arithmetic with the table fetched.
///
/// ## Max error
///
/// With step `h = 4.88e-4` the linear interpolation of `t`, whose curvature is
/// `|t″| = e^{−L} ≤ 1`, errs by at most `h²/8 = 3.0e-8` — worst in the first step, at `L = 0`,
/// and falling as `e^{−L}`. The f32 table entries and the f32 interpolation each add at most
/// half an ulp (≤ 6.0e-8 at `t ≈ 1`, and far less at small `t`); the f32-scaled index adds
/// nothing measurable, because the value's slope there is `e^{−L}/2048`. Measured against
/// `1.0 - (-L).exp()` in f64 over 2^21 samples of `L ∈ [0, 64]`: **max |Δ| = 7.1e-8**
/// (the unit test `tonemap_matches_the_direct_exp_formula` asserts ≤ 1e-7). For scale: 1e-7 in
/// linear light is 2.6e-5 of one 8-bit output step, and it is smaller than the f32 rounding
/// this function's result is stored with in the luminance plane.
#[inline]
pub(crate) fn tonemap_in(t: &TonemapLut, l: f64) -> f32 {
    if !(l > 0.0) {
        return 0.0;
    }
    if l >= TONEMAP_L_MAX {
        return 1.0;
    }
    // Index and interpolate in f32: the plane this lands in is f32, and the scaled index is
    // exact to 1e-7 of a step below `L = 1`. `min` covers the top of the domain, where the f32
    // scale rounds up to exactly `TONEMAP_LUT_N`; with a fixed-size table both taps are then
    // provably in bounds and the loop carries no bounds checks.
    let x = (l * TONEMAP_SCALE) as f32;
    let i = (x as usize).min(TONEMAP_LUT_N - 1);
    let f = x - i as f32;
    let a = t[i];
    a + (t[i + 1] - a) * f
}

/// [`tonemap_in`] with the table fetched — the same arithmetic, for tests and any non-hot
/// caller: `tonemap(l) == tonemap_in(tonemap_lut(), l)`. Compiled only for tests so the library
/// carries no unused entry point.
#[inline]
#[cfg(test)]
pub(crate) fn tonemap(l: f64) -> f32 {
    tonemap_in(tonemap_lut(), l)
}

/// Number of linear-light steps in the sRGB encode table.
const SRGB_LUT_N: usize = 65536;

/// `round(255 · srgb_encode(i / (N−1)))` for every table step, built once.
///
/// [`srgb_encode`] takes its power segment from [`crate::detmath`] (no libm `pow`), so the
/// table is byte-identical on every platform (issue #46; pinned by
/// `issue_46_srgb_lut_is_byte_pinned`).
fn srgb_lut() -> &'static [u8; SRGB_LUT_N] {
    use std::sync::OnceLock;
    static LUT: OnceLock<Box<[u8; SRGB_LUT_N]>> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = Box::new([0u8; SRGB_LUT_N]);
        let steps = (SRGB_LUT_N - 1) as f64;
        for (i, b) in t.iter_mut().enumerate() {
            let lin = i as f64 / steps;
            *b = (srgb_encode(lin) * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        t
    })
}

/// Linear light → the 8-bit sRGB byte `round(255 · srgb_encode(lin))` via a 65 536-entry table
/// (max deviation from the direct `powf` formula: 1 LSB; the table step is 7.6e-6 in linear
/// light). Non-finite or negative values encode to 0; ≥ 1 saturates to 255.
#[inline]
fn srgb_byte(lin: f64) -> u8 {
    if !(lin > 0.0) {
        return 0;
    }
    if lin >= 1.0 {
        return 255;
    }
    let idx = ((lin * (SRGB_LUT_N - 1) as f64) + 0.5) as usize;
    srgb_lut()[idx.min(SRGB_LUT_N - 1)]
}

/// A finite, non-negative value, or `fallback`.
#[inline]
fn sane(v: f64, fallback: f64) -> f64 {
    if v.is_finite() {
        v.max(0.0)
    } else {
        fallback
    }
}

/// Anti-aliased coverage of a 1-px line at `dist_px` from its centre (box filter).
#[inline]
fn line_aa(dist_px: f64) -> f64 {
    (0.5 + LINE_HALF_W_PX - dist_px.abs()).clamp(0.0, 1.0)
}

/// Linear luminance of the graticule at the faceplate point `(u, v)`.
///
/// Geometry (standard 8 × 10 division scope graticule, see `docs/crt-display.md`):
/// - `div_x` vertical lines at `x = −1 + 2i/div_x`, spanning `y ∈ [−0.8, 0.8]` (8 of the 10
/// divisions: the graticule is 8 divisions tall while the screen is 10 wide);
/// - `div_y` horizontal lines at `y = −0.8 + 1.6j/div_y`, spanning the full width;
/// - centre-row / centre-column ticks every `1/ticks_per_div` of a division, 0.02 frame units
/// long (±0.01), skipping the positions where a division line already sits.
///
/// Coverage is the distance to the line in pixels clamped to [0, 1]; crossing lines add.
fn graticule_lum(g: &Graticule, u: f64, v: f64, px_frame: f64) -> f64 {
    if !(px_frame > 0.0) || !u.is_finite() || !v.is_finite() {
        return 0.0;
    }
    let gain = sane(g.line_gain, 0.0);
    if gain <= 0.0 {
        return 0.0;
    }
    let dx = g.div_x.max(1) as f64;
    let dy = g.div_y.max(1) as f64;
    let step_x = 2.0 / dx; // division width
    let step_y = 1.6 / dy; // division height
    let mut cov = 0.0;

    // Vertical division lines, y ∈ [−0.8, 0.8].
    let i = ((u + 1.0) / step_x).round();
    if (0.0..=dx).contains(&i) {
        let x = -1.0 + i * step_x;
        let along = ((0.8 - v.abs()) / px_frame + 0.5).clamp(0.0, 1.0);
        cov += line_aa((u - x).abs() / px_frame) * along;
    }
    // Horizontal division lines, x ∈ [−1, 1].
    let j = ((v + 0.8) / step_y).round();
    if (0.0..=dy).contains(&j) {
        let y = -0.8 + j * step_y;
        cov += line_aa((v - y).abs() / px_frame);
    }
    // Ticks on the centre axes (short perpendicular marks every 1/ticks_per_div division).
    if g.show_ticks {
        let tpd = g.ticks_per_div.max(1) as i64;
        let tick_x = step_x / tpd as f64;
        let k = (u / tick_x).round() as i64;
        let k_max = (dx * tpd as f64 * 0.5) as i64;
        if k != 0 && k.abs() <= k_max && k % tpd != 0 {
            let x = k as f64 * tick_x;
            let along = ((TICK_HALF - v.abs()) / px_frame + 0.5).clamp(0.0, 1.0);
            cov += line_aa((u - x).abs() / px_frame) * along;
        }
        let tick_y = step_y / tpd as f64;
        let m = (v / tick_y).round() as i64;
        let m_max = (dy * tpd as f64 * 0.5) as i64;
        if m != 0 && m.abs() <= m_max && m % tpd != 0 {
            let y = m as f64 * tick_y;
            let along = ((TICK_HALF - u.abs()) / px_frame + 0.5).clamp(0.0, 1.0);
            cov += line_aa((v - y).abs() / px_frame) * along;
        }
    }
    gain * cov
}

/// Rounded-rectangle mask: 1 inside the faceplate, 0 outside, ~1 px AA edge.
fn rounded_rect(u: f64, v: f64, radius: f64, px_frame: f64) -> f64 {
    let r = radius.clamp(0.0, 0.999);
    let qx = u.abs() - (1.0 - r);
    let qy = v.abs() - (1.0 - r);
    let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
    (0.5 - d / px_frame).clamp(0.0, 1.0)
}

/// Reusable composite planes and per-frame geometry for [`CrtLook::render_with_into`]: the f32
/// luminance plane, the ÷8 halation trio, the ÷1/÷2 bloom pair, the two Gaussian kernels and the
/// band workers' [`Barrier`], all sized once per resolution.
///
/// A frame loop keeps one of these next to its output buffer. The first frame at a resolution
/// allocates the planes (and the barrier once); every later frame at the same resolution touches
/// no allocator apart from the band workers' own packets, and the planes keep their address and
/// length (see [`CrtScratch::grows`]).
#[derive(Debug, Default)]
pub struct CrtScratch {
    /// Full-res luminance plane, `res² + 1` f32 samples: index `res²` is the permanent zero
    /// sentinel the composite gathers outside the faceplate.
    lum: Vec<f32>,
    /// Bloom half-res (or full-res) pair: box downsample → row blur → column blur, both f32.
    /// Sized on demand by `render_with_into`, whose grid is ÷1 or ÷2 depending on σ.
    bloom_a: Vec<f32>,
    bloom_b: Vec<f32>,
    /// ÷8 halation planes (f64, `ceil(res/8)²` each): downsample, the two blur passes and their
    /// intermediate. Sized per resolution by [`CrtScratch::prepare`].
    halo_small: Vec<f64>,
    halo_tmp: Vec<f64>,
    halo_blur: Vec<f64>,
    /// Bloom blur kernel (f32) and halation kernel (f64), refilled **in place** every frame:
    /// their lengths depend only on σ, so a steady-state frame reallocates neither (issue #56).
    bloom_k: Vec<f32>,
    halo_k: Vec<f64>,
    /// The band workers' barrier, reused across frames (`Barrier` resets itself after every
    /// generation) and re-created only when the participant count changes.
    barrier: Option<Arc<Barrier>>,
    barrier_n: usize,
    /// Resolution the full-res / ÷8 planes are sized for; `None` before the first render.
    res: Option<u32>,
    /// How many times the planes have been (re)sized to a new resolution.
    grows: u64,
}

impl CrtScratch {
    /// An empty scratch: no planes until the first render.
    pub const fn new() -> Self {
        Self {
            lum: Vec::new(),
            bloom_a: Vec::new(),
            bloom_b: Vec::new(),
            halo_small: Vec::new(),
            halo_tmp: Vec::new(),
            halo_blur: Vec::new(),
            bloom_k: Vec::new(),
            halo_k: Vec::new(),
            barrier: None,
            barrier_n: 0,
            res: None,
            grows: 0,
        }
    }

    /// Resolution the scratch planes are sized for, or `None` before the first render.
    pub fn res(&self) -> Option<u32> {
        self.res
    }

    /// How many times the scratch has (re)sized its planes.
    ///
    /// One per **new resolution**: the first render bumps it to 1, every further frame at a
    /// resolution the scratch already holds leaves it alone, and a render at a different
    /// resolution bumps it exactly once more. It counts plane-resize *events*, not `Vec`
    /// allocations — a resize that fits the capacity already held (e.g. 1024² → 512² → 1024²)
    /// still bumps, and the bloom pair is sized by its own first frame, not here. The kernels
    /// and the barrier are not resolution planes and never bump it.
    pub fn grows(&self) -> u64 {
        self.grows
    }

    /// The band workers' barrier for `n` participants, created on first use and reused after
    /// that (`Barrier` resets itself once every participant has arrived).
    fn barrier(&mut self, n: usize) -> Arc<Barrier> {
        let n = n.max(1);
        if self.barrier.is_none() || self.barrier_n != n {
            self.barrier = Some(Arc::new(Barrier::new(n)));
            self.barrier_n = n;
        }
        Arc::clone(self.barrier.as_ref().expect("barrier just built"))
    }

    /// Size the full-res and ÷8 planes for `res`, doing nothing when they already are.
    fn prepare(&mut self, res: usize) {
        if self.res == Some(res as u32) {
            return;
        }
        let n = res * res;
        let m = res.div_ceil(8).max(1);
        let coarse = m * m;
        self.lum.resize(n + 1, 0.0);
        self.halo_small.resize(coarse, 0.0);
        self.halo_tmp.resize(coarse, 0.0);
        self.halo_blur.resize(coarse, 0.0);
        self.res = Some(res as u32);
        self.grows += 1;
    }
}

// The scratch `CrtLook::render_with` borrows: one per thread, so repeated one-shot calls
// (`CrtLook::render`, `owb view`, tests) reuse their planes instead of reallocating them.
thread_local! {
    static SCRATCH: std::cell::RefCell<CrtScratch> =
        const { std::cell::RefCell::new(CrtScratch::new()) };
}

/// Bloom grid factor: `2` when the blur is wide enough to be band-limited on a ÷2 grid
/// (σ ≥ 2.5 px), `1` otherwise. At small resolutions (σ = 0.0035·res < 2.5 px, e.g. 512² →
/// σ = 1.8 px) the blur stays at full resolution because a ÷2 grid would visibly change the
/// bloom (measured: max |Δ| 12 LSB at 512² vs 2 LSB at 1024²).
#[inline]
fn bloom_grid_factor(sigma_px: f64) -> usize {
    if sigma_px >= 2.5 {
        2
    } else {
        1
    }
}

/// Fill `k` in place with the normalised **f32** Gaussian for the bloom grid σ (f32 weights,
/// normalised in f64) and return its half-width.
///
/// The buffer is the scratch's (issue #56: this used to be a fresh `Vec` per frame). Its length
/// depends only on σ, so a steady-state frame only rewrites the few taps.
fn fill_bloom_kernel(k: &mut Vec<f32>, sigma_px: f64, f: usize, m: usize) -> usize {
    let sigma = (sigma_px / f as f64).max(1e-6);
    let radius = ((3.0 * sigma).ceil() as usize).clamp(1, m);
    k.resize(2 * radius + 1, 0.0);
    let inv = 1.0 / sigma;
    let mut sum = 0.0f64;
    for (i, kv) in k.iter_mut().enumerate() {
        let d = (i as f64 - radius as f64) * inv;
        let v = (-0.5 * d * d).exp();
        *kv = v as f32;
        sum += v;
    }
    let norm = (1.0 / sum) as f32;
    for kv in k.iter_mut() {
        *kv *= norm;
    }
    radius
}

/// Fill `k` in place with the normalised **f64** Gaussian of radius 3σ (clamped to the plane
/// size) for the halation blur, and return its half-width.
fn fill_halo_kernel(k: &mut Vec<f64>, sigma_px: f64, max_radius: usize) -> usize {
    let sigma = sigma_px.max(1e-6);
    let radius = ((3.0 * sigma).ceil() as usize).clamp(1, max_radius.max(1));
    k.resize(2 * radius + 1, 0.0);
    let inv = 1.0 / sigma;
    let mut sum = 0.0;
    for (i, w) in k.iter_mut().enumerate() {
        let d = (i as f64 - radius as f64) * inv;
        *w = (-0.5 * d * d).exp();
        sum += *w;
    }
    for w in k.iter_mut() {
        *w /= sum;
    }
    radius
}

/// One participant's row band of a `rows`-tall plane: `[y0, y1)`.
///
/// The split is the one the per-pass `thread::scope`s used (`rows.div_ceil(threads)` rows per
/// band, in order), so the band boundaries — and with them every row's arithmetic — are the same
/// as before issue #56. A band can be empty when `threads` exceeds the band count; that
/// participant does no work but still takes part in every barrier.
#[inline]
pub(crate) fn band_rows(t: usize, threads: usize, rows: usize) -> (usize, usize) {
    let rows_per = rows.div_ceil(threads.max(1));
    let y0 = (t * rows_per).min(rows);
    let y1 = (y0 + rows_per).min(rows);
    (y0, y1)
}

/// A plane handed to the band workers as a raw pointer (see [`Bands::run`] for the invariant
/// that makes the `unsafe` accesses sound).
///
/// The frame owns every plane as `&mut` for the whole call and hands the workers raw pointers
/// instead of `&mut [T]` because a stage needs *shared* reads of one plane and *disjoint mutable*
/// rows of another at the same time — which the borrow checker cannot express across one scope.
/// One invariant, stated once here and repeated at each `unsafe` use: **a stage reads at most one
/// plane and writes exactly one other plane** (never the one it reads), each participant writes
/// only its own row band, and the barrier between two stages closes a stage's writes before the
/// next stage reads them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlanePtr<T> {
    p: *mut T,
    len: usize,
}

// SAFETY: see the type's doc. The pointer comes from a `Vec` the frame owns for longer than the
// scope, and every dereference is either a whole-plane read of a plane no participant writes or
// an exclusive write of the participant's own rows.
unsafe impl<T> Send for PlanePtr<T> {}
unsafe impl<T> Sync for PlanePtr<T> {}

impl<T> PlanePtr<T> {
    pub(crate) fn new(v: &mut Vec<T>) -> Self {
        Self {
            p: v.as_mut_ptr(),
            len: v.len(),
        }
    }

    /// The whole plane, read-only.
    ///
    /// # Safety
    ///
    /// Only for a stage's *source* plane: no participant may hold a mutable slice of it while a
    /// stage that reads it is running.
    pub(crate) unsafe fn all(&self) -> &[T] {
        // SAFETY: the caller upholds the band discipline; `p`/`len` come from a live `Vec` that
        // outlives the scope.
        unsafe { std::slice::from_raw_parts(self.p, self.len) }
    }

    /// Rows `[y0, y1)` of a `row_len`-wide plane, exclusively.
    ///
    /// # Safety
    ///
    /// The rows must be the calling participant's own band (so no two participants write the same
    /// element) and no participant may read this plane during the same stage.
    // `&self -> &mut` is the point of the type: the exclusivity is the band discipline documented
    // on the struct, not something the borrow checker can see.
    #[allow(clippy::mut_from_ref)]
    pub(crate) unsafe fn rows_mut(&self, y0: usize, y1: usize, row_len: usize) -> &mut [T] {
        debug_assert!(y1 <= self.len / row_len.max(1));
        // SAFETY: as above; `y1 * row_len <= len` follows from the band bounds.
        unsafe { std::slice::from_raw_parts_mut(self.p.add(y0 * row_len), (y1 - y0) * row_len) }
    }
}

/// Everything one band worker needs for a frame: the planes as [`PlanePtr`]s, the frame's
/// read-only parameters and the two blur kernels.
struct Bands<'a> {
    tables: &'a CrtTables,
    tm: &'a TonemapLut,
    chroma: [f64; 3],
    glass: f64,
    desat_gain: f64,
    res: usize,
    /// Bloom grid side and its factor (÷1 or ÷2).
    m: usize,
    f: usize,
    /// ÷8 halation grid side.
    m8: usize,
    bloom_on: bool,
    halo_on: bool,
    bloom_gain: f32,
    halo_gain: f64,
    k_bloom: &'a [f32],
    kr_bloom: usize,
    k_halo: &'a [f64],
    kr_halo: usize,
    lum: PlanePtr<f32>,
    bloom_a: PlanePtr<f32>,
    bloom_b: PlanePtr<f32>,
    halo_small: PlanePtr<f64>,
    halo_tmp: PlanePtr<f64>,
    halo_blur: PlanePtr<f64>,
    out: PlanePtr<u8>,
}

impl Bands<'_> {
    /// One participant's frame: its own row band of every banded stage, in the order the stages
    /// hand a plane to one another, with a barriered wait between them.
    ///
    /// Every participant runs this same sequence with the same (frame-level) conditions, so the
    /// number of `barrier.wait()` calls is identical on all of them — including participants
    /// whose band is empty, which wait without doing work.
    fn run(&self, t: usize, threads: usize, barrier: &Barrier) {
        let res = self.res;
        let (y0, y1) = band_rows(t, threads, res);

        // 2 — bloom: ÷f box downsample → rows → columns → bilinear upsample-add, all in f32 on
        // the linear luminance plane (the order of the pre-#56 frame: spread first, tone map
        // afterwards).
        if self.bloom_on {
            let (g0, g1) = band_rows(t, threads, self.m);
            if g0 < g1 {
                // SAFETY: reads all of `lum` (immutable here — the serial energy fill that
                // precedes the scope is closed) and writes this participant's rows of `bloom_a`.
                let (src, dst) = unsafe { (self.lum.all(), self.bloom_a.rows_mut(g0, g1, self.m)) };
                bloom_grid_band(src, res, self.f, dst, self.m, g0, g1);
            }
            barrier.wait();
            if g0 < g1 {
                // SAFETY: reads all of `bloom_a` (joined above) and writes this participant's
                // rows of the *other* bloom plane.
                let (src, dst) =
                    unsafe { (self.bloom_a.all(), self.bloom_b.rows_mut(g0, g1, self.m)) };
                blur_f32_band(src, dst, self.m, self.k_bloom, self.kr_bloom, false, g0, g1);
            }
            barrier.wait();
            if g0 < g1 {
                // SAFETY: reads all of `bloom_b` (joined above) and writes this participant's
                // rows of `bloom_a`.
                let (src, dst) =
                    unsafe { (self.bloom_b.all(), self.bloom_a.rows_mut(g0, g1, self.m)) };
                blur_f32_band(src, dst, self.m, self.k_bloom, self.kr_bloom, true, g0, g1);
            }
            barrier.wait();
            if y0 < y1 {
                // SAFETY: reads the whole bloom grid (joined above) and adds into this
                // participant's rows of `lum`.
                let (src, dst) = unsafe { (self.bloom_a.all(), self.lum.rows_mut(y0, y1, res)) };
                bloom_upsample_band(
                    src,
                    self.m,
                    dst,
                    res,
                    self.bloom_gain,
                    &self.tables.bloom2,
                    y0,
                );
            }
            barrier.wait();
        }

        // 2b — halation: ÷8 box downsample → rows → columns → bilinear upsample-add, all f64
        // except the upsample's add into the f32 plane.
        if self.halo_on {
            let (h0, h1) = band_rows(t, threads, self.m8);
            if h0 < h1 {
                // SAFETY: reads all of `lum` (the bloom's adds are joined above) and writes this
                // participant's cells of the ÷8 plane.
                let (src, dst) =
                    unsafe { (self.lum.all(), self.halo_small.rows_mut(h0, h1, self.m8)) };
                downsample8_band(src, res, dst, self.m8, h0, h1);
            }
            barrier.wait();
            if h0 < h1 {
                // SAFETY: reads all of `halo_small` (joined above) and writes this participant's
                // rows of the intermediate plane.
                let (src, dst) = unsafe {
                    (
                        self.halo_small.all(),
                        self.halo_tmp.rows_mut(h0, h1, self.m8),
                    )
                };
                blur_f64_band(
                    src,
                    dst,
                    self.m8,
                    self.k_halo,
                    self.kr_halo as isize,
                    false,
                    h0,
                    h1,
                );
            }
            barrier.wait();
            if h0 < h1 {
                // SAFETY: reads all of `halo_tmp` (joined above) and writes this participant's
                // rows of the blurred plane.
                let (src, dst) = unsafe {
                    (
                        self.halo_tmp.all(),
                        self.halo_blur.rows_mut(h0, h1, self.m8),
                    )
                };
                blur_f64_band(
                    src,
                    dst,
                    self.m8,
                    self.k_halo,
                    self.kr_halo as isize,
                    true,
                    h0,
                    h1,
                );
            }
            barrier.wait();
            if y0 < y1 {
                // SAFETY: reads the whole ÷8 plane (joined above) and adds into this
                // participant's rows of `lum`.
                let (src, dst) = unsafe { (self.halo_blur.all(), self.lum.rows_mut(y0, y1, res)) };
                upsample8_band(
                    src,
                    self.m8,
                    dst,
                    res,
                    self.halo_gain,
                    &self.tables.halo,
                    y0,
                );
            }
            barrier.wait();
        }

        // 3 — soft shoulder: `t = 1 − e^{−L}` over this participant's rows of the plane. The
        // sentinel 0 maps to 0. `tonemap_in` interpolates the shared 65 536-step table (≤ 1e-7 in
        // linear light; see its doc) and clamps `L` where the exponential saturates in f32.
        //
        // This participant's rows were written by its own bloom/halation upsample, but the wait
        // above still matters: it closes every participant's adds before the composite reads
        // rows outside its own band.
        if y0 < y1 {
            // SAFETY: own rows of `lum`, read and written by this participant alone.
            let lum = unsafe { self.lum.rows_mut(y0, y1, res) };
            tonemap_band(lum, self.tm);
        }
        barrier.wait();

        // 4..7 — per output pixel: gather the warped trace and the graticule from the cached
        // tables, tone-map colour, mask, encode.
        if y0 < y1 {
            // SAFETY: reads all of `lum` (every stage above is joined) and writes this
            // participant's rows of the output buffer.
            let (lum, out) = unsafe { (self.lum.all(), self.out.rows_mut(y0, y1, res * 3)) };
            composite_band(
                self.tables,
                lum,
                res,
                y0,
                self.glass,
                self.desat_gain,
                &self.chroma,
                out,
            );
        }
    }
}

/// Stage: `t = 1 − e^{−L}` over a slice of the luminance plane (`lum` is the band's rows).
fn tonemap_band(lum: &mut [f32], tm: &TonemapLut) {
    for l in lum.iter_mut() {
        *l = tonemap_in(tm, f64::from(*l));
    }
}

/// Stage: box-downsample by `f` (1 = full res, 2 = ÷2 grid, mean-preserving) of the luminance
/// plane into `dst`, this participant's rows `[g0, g1)` of the `m`-wide bloom grid.
fn bloom_grid_band(
    lum: &[f32],
    res: usize,
    f: usize,
    dst: &mut [f32],
    m: usize,
    g0: usize,
    g1: usize,
) {
    debug_assert_eq!(dst.len(), (g1 - g0) * m);
    if f == 1 {
        // The grid *is* the plane, so the "downsample" is the identity copy.
        dst.copy_from_slice(&lum[g0 * res..g1 * res]);
        return;
    }
    // Box-downsample by 2 (mean-preserving; an odd size repeats the last row/column).
    for (local, row) in dst.chunks_mut(m).enumerate() {
        let y = g0 + local;
        let y0 = 2 * y;
        let y1 = (y0 + 1).min(res - 1);
        let r0 = &lum[y0 * res..(y0 + 1) * res];
        let r1 = &lum[y1 * res..(y1 + 1) * res];
        for x in 0..m {
            let x0 = 2 * x;
            let x1 = (x0 + 1).min(res - 1);
            row[x] = (r0[x0] + r0[x1] + r1[x0] + r1[x1]) * 0.25;
        }
    }
}

/// Stage: one pass of the separable Gaussian on the f32 bloom grid — rows (`!vertical`) or
/// columns — from all of `src` into this participant's rows `[g0, g1)` of `dst`.
fn blur_f32_band(
    src: &[f32],
    dst: &mut [f32],
    m: usize,
    k: &[f32],
    r: usize,
    vertical: bool,
    g0: usize,
    g1: usize,
) {
    debug_assert_eq!(dst.len(), (g1 - g0) * m);
    let last = m - 1;
    if vertical {
        for (local, row) in dst.chunks_mut(m).enumerate() {
            let y = g0 + local;
            let lo = y.saturating_sub(r);
            let hi = (y + r).min(last);
            for x in 0..m {
                let mut acc = 0.0f32;
                for sy in lo..=hi {
                    acc += src[sy * m + x] * k[sy + r - y];
                }
                row[x] = acc;
            }
        }
    } else {
        for (local, row) in dst.chunks_mut(m).enumerate() {
            let y = g0 + local;
            let base = y * m;
            for x in 0..m {
                let lo = x.saturating_sub(r);
                let hi = (x + r).min(last);
                let mut acc = 0.0f32;
                for sx in lo..=hi {
                    acc += src[base + sx] * k[sx + r - x];
                }
                row[x] = acc;
            }
        }
    }
}

/// Stage: bilinear upsample-add of the bloom grid into this participant's rows of the luminance
/// plane, starting at row `y0` (`m == res` means the grid is the plane, so the map is identity).
fn bloom_upsample_band(
    grid: &[f32],
    m: usize,
    dst: &mut [f32],
    res: usize,
    gain32: f32,
    taps: &[GridTap],
    y0: usize,
) {
    if m == res {
        for (d, &v) in dst.iter_mut().zip(grid[y0 * res..].iter()) {
            *d += gain32 * v;
        }
        return;
    }
    debug_assert_eq!(taps.len(), res);
    // Bilinear upsample on the ÷2 grid (`(p + 0.5)/f − 0.5`, edges clamp) with the taps
    // precomputed in `CrtTables`.
    for (local, row) in dst.chunks_mut(res).enumerate() {
        let y = y0 + local;
        let yt = taps[y];
        let gy0 = yt.i0 as usize;
        let gy1 = yt.i1 as usize;
        let ty = yt.t;
        for x in 0..res {
            let xt = taps[x];
            let x0 = xt.i0 as usize;
            let x1 = xt.i1 as usize;
            let tx = xt.t;
            let top = grid[gy0 * m + x0] * (1.0 - tx) + grid[gy0 * m + x1] * tx;
            let bot = grid[gy1 * m + x0] * (1.0 - tx) + grid[gy1 * m + x1] * tx;
            let v = top * (1.0 - ty) + bot * ty;
            row[x] += gain32 * v;
        }
    }
}

/// Stage: box-average down by 8 (mean-preserving) of the luminance plane into this participant's
/// cells `[c0, c1)` of the `m`-wide ÷8 plane.
///
/// Reads the f32 luminance plane and accumulates the 64-sample box in f64, so the halation's own
/// blur (which stays f64, see [`blur_f64_band`]) starts from the same mean the f64 plane produced.
fn downsample8_band(src: &[f32], res: usize, dst: &mut [f64], m: usize, c0: usize, c1: usize) {
    debug_assert_eq!(dst.len(), (c1 - c0) * m);
    for (local, row) in dst.chunks_mut(m).enumerate() {
        let cy = c0 + local;
        let y0 = cy * 8;
        let y1 = (y0 + 8).min(res);
        let ch = (y1 - y0) as f64;
        for cx in 0..m {
            let x0 = cx * 8;
            let x1 = (x0 + 8).min(res);
            let cw = (x1 - x0) as f64;
            let mut sum = 0.0f64;
            for y in y0..y1 {
                let srow = &src[y * res..(y + 1) * res];
                for x in x0..x1 {
                    sum += srow[x] as f64;
                }
            }
            row[cx] = if cw > 0.0 && ch > 0.0 {
                sum / (cw * ch)
            } else {
                0.0
            };
        }
    }
}

/// Stage: one pass of the f64 separable Gaussian on the ÷8 halation grid — rows (`!vertical`) or
/// columns, edges clamp — from all of `src` into this participant's rows of `dst`.
fn blur_f64_band(
    src: &[f64],
    dst: &mut [f64],
    m: usize,
    k: &[f64],
    r: isize,
    vertical: bool,
    g0: usize,
    g1: usize,
) {
    debug_assert_eq!(dst.len(), (g1 - g0) * m);
    let last = m as isize - 1;
    if vertical {
        for (local, row) in dst.chunks_mut(m).enumerate() {
            let y = g0 + local;
            for x in 0..m {
                let mut acc = 0.0;
                for (j, &w) in k.iter().enumerate() {
                    let sy = (y as isize + j as isize - r).clamp(0, last) as usize;
                    acc += src[sy * m + x] * w;
                }
                row[x] = acc;
            }
        }
    } else {
        for (local, row) in dst.chunks_mut(m).enumerate() {
            let y = g0 + local;
            let src_row = y * m;
            for x in 0..m {
                let mut acc = 0.0;
                for (j, &w) in k.iter().enumerate() {
                    let sx = (x as isize + j as isize - r).clamp(0, last) as usize;
                    acc += src[src_row + sx] * w;
                }
                row[x] = acc;
            }
        }
    }
}

/// Stage: bilinear upsample of the ÷8 plane (f64), added into this participant's rows of the f32
/// luminance plane with `gain` (the bilinear blend runs in f64 and the sum is rounded once into
/// f32).
fn upsample8_band(
    small: &[f64],
    m: usize,
    dst: &mut [f32],
    res: usize,
    gain: f64,
    taps: &[GridTap],
    y0: usize,
) {
    debug_assert_eq!(taps.len(), res);
    for (local, row) in dst.chunks_mut(res).enumerate() {
        let y = y0 + local;
        let yt = taps[y];
        let gy0 = yt.i0 as usize;
        let gy1 = yt.i1 as usize;
        let ty = f64::from(yt.t);
        for x in 0..res {
            let xt = taps[x];
            let x0 = xt.i0 as usize;
            let x1 = xt.i1 as usize;
            let tx = f64::from(xt.t);
            let a = small[gy0 * m + x0] * (1.0 - tx) + small[gy0 * m + x1] * tx;
            let b = small[gy1 * m + x0] * (1.0 - tx) + small[gy1 * m + x1] * tx;
            row[x] = (f64::from(row[x]) + gain * (a * (1.0 - ty) + b * ty)) as f32;
        }
    }
}

/// Stage: this participant's rows of the composite — the bilinear gather, the tone map's colour,
/// the hot-core desaturation and the sRGB encode, one [`composite_row_tables`] call per row.
#[allow(clippy::too_many_arguments)]
fn composite_band(
    tables: &CrtTables,
    lum: &[f32],
    res: usize,
    y0: usize,
    glass: f64,
    desat_gain: f64,
    chroma: &[f64; 3],
    out: &mut [u8],
) {
    for (local, row) in out.chunks_mut(res * 3).enumerate() {
        composite_row_tables(tables, lum, res, y0 + local, glass, desat_gain, chroma, row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- helpers -------------------------------------------------------------------------

    /// Splat `energy` along the closed polyline `pts` with `Beam`'s deposit rule: constant
    /// energy per sample, spread uniformly along the segment at ≤ 0.5 px steps, bilinear.
    fn splat_polyline(res: u32, pts: &[(f64, f64)], energy: f64) -> Vec<f64> {
        let n = res as usize;
        let mut out = vec![0.0f64; n * n];
        if pts.is_empty() {
            return out;
        }
        let scale = (res - 1) as f64;
        for i in 0..pts.len() {
            let (x0, y0) = pts[i];
            let (x1, y1) = pts[(i + 1) % pts.len()];
            let px0 = (x0 * 0.5 + 0.5) * scale;
            let py0 = (y0 * 0.5 + 0.5) * scale;
            let px1 = (x1 * 0.5 + 0.5) * scale;
            let py1 = (y1 * 0.5 + 0.5) * scale;
            let (dx, dy) = (px1 - px0, py1 - py0);
            let steps = (((dx * dx + dy * dy).sqrt() / 0.5).ceil() as usize).max(1);
            let e = energy / steps as f64;
            for s in 0..steps {
                let t = (s as f64 + 0.5) / steps as f64;
                let (px, py) = (px0 + t * dx, py0 + t * dy);
                let ix = px.floor();
                let iy = py.floor();
                let (fx, fy) = (px - ix, py - iy);
                let (ix, iy) = (ix as i64, iy as i64);
                for (ox, oy, w) in [
                    (ix, iy, (1.0 - fx) * (1.0 - fy)),
                    (ix + 1, iy, fx * (1.0 - fy)),
                    (ix, iy + 1, (1.0 - fx) * fy),
                    (ix + 1, iy + 1, fx * fy),
                ] {
                    if ox >= 0 && oy >= 0 && ox < n as i64 && oy < n as i64 {
                        out[oy as usize * n + ox as usize] += e * w;
                    }
                }
            }
        }
        out
    }

    /// One hot pixel of energy `e` at pixel `(px, py)`.
    fn hot_pixel(res: u32, px: u32, py: u32, e: f64) -> Vec<f64> {
        let mut v = vec![0.0f64; (res * res) as usize];
        v[(py * res + px) as usize] = e;
        v
    }

    fn max_channel(img: &[u8]) -> u8 {
        img.iter().copied().max().unwrap_or(0)
    }

    fn pixel(img: &[u8], res: u32, x: u32, y: u32) -> [u8; 3] {
        let i = 3 * ((y * res + x) as usize);
        [img[i], img[i + 1], img[i + 2]]
    }

    /// sRGB opto-electronic inverse (IEC 61966-2-1), for comparing linear ratios.
    fn srgb_decode(v: f64) -> f64 {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }

    /// Local maxima of a row, above `thresh`, at least `sep` px apart.
    fn row_peaks(row: &[u8], thresh: u8, sep: usize) -> Vec<usize> {
        let mut peaks = Vec::new();
        let mut x = 0;
        while x < row.len() {
            if row[x] >= thresh && (x == 0 || row[x] >= row[x - 1]) {
                let mut end = x;
                while end + 1 < row.len() && row[end + 1] >= thresh && row[end + 1] >= row[end] {
                    end += 1;
                }
                let mut best = x;
                for i in x..=end {
                    if row[i] > row[best] {
                        best = i;
                    }
                }
                if peaks.last().map_or(true, |&p: &usize| best >= p + sep) {
                    peaks.push(best);
                }
                x = end + 1;
            } else {
                x += 1;
            }
        }
        peaks
    }

    // ---- acceptance ----------------------------------------------------------------------

    #[test]
    fn crt_render_shape_and_determinism() {
        let l = CrtLook {
            res: 256,
            graticule: Some(Graticule::default()),
            ..CrtLook::default()
        };
        let pts: Vec<(f64, f64)> = (0..256)
            .map(|i| {
                let a = std::f64::consts::TAU * i as f64 / 256.0;
                (0.7 * a.cos(), 0.6 * a.sin())
            })
            .collect();
        let e = splat_polyline(256, &pts, 1.0);
        let a = l.render(&e);
        let b = l.render(&e);
        assert_eq!(a.len(), 3 * 256 * 256, "RGB8, 3·res·res");
        assert_eq!(a, b, "render must be deterministic");
    }

    #[test]
    fn crt_blank_energy_is_dark() {
        let res = 128;
        let e = vec![0.0f64; (res * res) as usize];

        // No glass, no graticule: the black frame encodes to black.
        let mut l = CrtLook {
            res,
            graticule: None,
            glass: 0.0,
            ..CrtLook::default()
        };
        assert!(
            max_channel(&l.render(&e)) <= 2,
            "blank + no glass must be black"
        );

        // Default glass: the tube is never pure black, but the background stays dark.
        l.glass = CrtLook::default().glass;
        let img = l.render(&e);
        assert!(
            max_channel(&img) <= 16,
            "glass veil is too bright: {}",
            max_channel(&img)
        );
    }

    #[test]
    fn crt_trace_colour_is_p31() {
        let res = 128u32;
        let px = 64u32;
        // Isolate the colour: no graticule, no bloom, no vignette, no curvature, no glass.
        let base = CrtLook {
            res,
            graticule: None,
            bloom: 0.0,
            halo: 0.0,
            vignette: 0.0,
            curvature: 0.0,
            corner_radius: 0.0,
            glass: 0.0,
            highlight_desat: 0.0,
            ..CrtLook::default()
        };
        let p31 = linear_srgb(crate::phosphor::P31_XY);
        let m = p31.iter().cloned().fold(0.0f64, f64::max);
        let expect = [p31[0] / m, p31[1] / m, p31[2] / m];

        // (a) Dim trace (t ≈ 0.2): sRGB is non-linear, so the *encoded* ratios of a dim trace
        // are not the full-scale ones — decode first; the hue must be the P31 chroma.
        let l = CrtLook {
            exposure: -0.8f64.ln(),
            ..base.clone()
        };
        let p = pixel(&l.render(&hot_pixel(res, px, px, 1.0)), res, px, px);
        assert!(
            p[1] > p[0] && p[1] > p[2],
            "P31 must be G-dominant, got {p:?}"
        );
        let g = srgb_decode(p[1] as f64 / 255.0);
        let r = srgb_decode(p[0] as f64 / 255.0) / g;
        let b = srgb_decode(p[2] as f64 / 255.0) / g;
        assert!((r - expect[0]).abs() < 0.01, "linear R/G {r} vs {expect:?}");
        assert!((b - expect[2]).abs() < 0.01, "linear B/G {b} vs {expect:?}");

        // (b) Full-scale trace: the encoded chroma is the documented 8-bit P31 (61, 255, 111),
        // i.e. R/G = 0.241 and B/G = 0.436.
        let l = CrtLook {
            exposure: 20.0,
            ..base.clone()
        };
        let p = pixel(&l.render(&hot_pixel(res, px, px, 1.0)), res, px, px);
        assert_eq!(p[1], 255, "full scale must saturate G, got {p:?}");
        let rg = p[0] as f64 / p[1] as f64;
        let bg = p[2] as f64 / p[1] as f64;
        assert!((rg - 0.241).abs() <= 0.03, "encoded R/G {rg} vs 0.241");
        assert!((bg - 0.436).abs() <= 0.03, "encoded B/G {bg} vs 0.436");

        // (c) A hot core desaturates toward white (highlight_desat 0.35 at t → 1).
        let l = CrtLook {
            exposure: 1.0,
            highlight_desat: CrtLook::default().highlight_desat,
            ..base
        };
        let p = pixel(&l.render(&hot_pixel(res, px, px, 50.0)), res, px, px);
        assert_eq!(p[1], 255);
        assert!(
            p[0] as f64 / p[1] as f64 > 0.55 && p[2] as f64 / p[1] as f64 > 0.55,
            "hot core must move toward white, got {p:?}"
        );
    }

    #[test]
    fn crt_graticule_positions() {
        let res = 512u32;
        let n = (res * res) as usize;
        let blank = vec![0.0f64; n];
        let g = Graticule::default();
        let l = CrtLook {
            res,
            graticule: Some(g.clone()),
            glass: 0.0,
            curvature: 0.0,
            ..CrtLook::default()
        };

        // A row between two horizontal divisions: only the vertical division lines cross it.
        let iy = 128u32;
        let img = l.render(&blank);
        let row: Vec<u8> = (0..res).map(|ix| pixel(&img, res, ix, iy)[1]).collect();
        let peaks = row_peaks(&row, 30, 3);
        let denom = (res - 1) as f64;
        for i in 0..=g.div_x {
            let expect = (i as f64 / g.div_x as f64) * denom;
            let hit = peaks.iter().any(|&p| (p as f64 - expect).abs() <= 2.0);
            assert!(
                hit,
                "no vertical line at division {i} (x = {expect:.1} px): {peaks:?}"
            );
        }

        // Ticks on the centre row: a row just above it (the centre row itself carries the
        // y = 0 division line) sees the ticks but not the line.
        let tick_row = 253u32;
        let row: Vec<u8> = (0..res)
            .map(|ix| pixel(&img, res, ix, tick_row)[1])
            .collect();
        let peaks = row_peaks(&row, 25, 3);
        let centre = (denom * 0.5) as usize;
        let right = peaks.iter().filter(|&&p| p > centre + 1).count();
        assert!(
            right >= 9,
            "expected ≥ 9 centre-axis ticks per half-axis, got {right}: {peaks:?}"
        );

        // show_ticks = false removes them, leaving only the division lines.
        let l_off = CrtLook {
            graticule: Some(Graticule {
                show_ticks: false,
                ..g.clone()
            }),
            ..l.clone()
        };
        let img_off = l_off.render(&blank);
        let row_off: Vec<u8> = (0..res)
            .map(|ix| pixel(&img_off, res, ix, tick_row)[1])
            .collect();
        let peaks_off = row_peaks(&row_off, 25, 3);
        let right_off = peaks_off.iter().filter(|&&p| p > centre + 1).count();
        assert!(
            right_off < 9,
            "ticks must vanish with show_ticks = false, got {right_off}: {peaks_off:?}"
        );
        // The division lines themselves survive.
        for i in 1..g.div_x {
            let expect = (i as f64 / g.div_x as f64) * denom;
            assert!(
                peaks_off.iter().any(|&p| (p as f64 - expect).abs() <= 2.0),
                "division {i} vanished with show_ticks = false"
            );
        }
    }

    #[test]
    fn crt_bloom_and_halo_spread() {
        let res = 512u32;
        let c = 256u32;
        let base = CrtLook {
            res,
            graticule: None,
            glass: 0.0,
            vignette: 0.0,
            curvature: 0.0,
            corner_radius: 0.0,
            ..CrtLook::default()
        };
        let e = hot_pixel(res, c, c, 40.0);

        // No spread: everything stays on the deposited pixel (≤ 2 px).
        let flat = CrtLook {
            bloom: 0.0,
            halo: 0.0,
            ..base.clone()
        };
        let img = flat.render(&e);
        for d in 2..40u32 {
            assert_eq!(
                pixel(&img, res, c + d, c)[1],
                0,
                "energy leaked {d} px sideways without bloom"
            );
            assert_eq!(
                pixel(&img, res, c, c + d)[1],
                0,
                "energy leaked {d} px vertically without bloom"
            );
        }

        // Defaults: neighbours ≥ 3 px away and the wide halo ≥ 20 px away are lit.
        let img = base.render(&e);
        let near = pixel(&img, res, c + 3, c)[1];
        let wide = pixel(&img, res, c + 20, c)[1];
        let wide_diag = pixel(&img, res, c + 15, c + 15)[1];
        assert!(near >= 8, "bloom must reach 3 px, got {near}");
        assert!(wide > 0, "halation must reach 20 px, got {wide}");
        assert!(
            wide_diag > 0,
            "halation must reach 21 px diagonally, got {wide_diag}"
        );
        // …and it falls off: the tight bloom outweighs the wide halo tail.
        assert!(
            near > wide,
            "bloom ({near}) must outweigh the halo tail ({wide})"
        );
    }

    #[test]
    fn crt_curvature_warps_the_image() {
        let res = 512u32;
        let denom = (res - 1) as f64;
        // Hot spot at x ≈ +0.503 (pixel 384), on the centre row.
        let px = 384u32;
        let e = hot_pixel(res, px, 256, 1.0);
        let base = CrtLook {
            res,
            graticule: None,
            glass: 0.0,
            vignette: 0.0,
            corner_radius: 0.0,
            exposure: 0.5, // unsaturated core, so the peak parabola is well conditioned
            ..CrtLook::default()
        };

        // Sub-pixel peak along the centre row (parabolic fit): bright, unsaturated, so the
        // parabola is well conditioned.
        let peak = |img: &[u8]| -> f64 {
            let mut best = px - 40;
            let mut best_v = 0u8;
            for ix in px - 40..=px + 60 {
                let v = pixel(img, res, ix, 256)[1];
                if v > best_v {
                    best_v = v;
                    best = ix;
                }
            }
            let l = pixel(img, res, best - 1, 256)[1] as f64;
            let c = best_v as f64;
            let r = pixel(img, res, best + 1, 256)[1] as f64;
            let den = l - 2.0 * c + r;
            let d = if den.abs() < 1e-9 {
                0.0
            } else {
                0.5 * (l - r) / den
            };
            best as f64 + d.clamp(-0.5, 0.5)
        };

        let at0 = peak(
            &CrtLook {
                curvature: 0.0,
                ..base.clone()
            }
            .render(&e),
        );
        let at_c = peak(
            &CrtLook {
                curvature: 0.15,
                ..base
            }
            .render(&e),
        );

        // The spot sits at pixel 384; with curvature 0 it stays put.
        assert!(
            (at0 - px as f64).abs() <= 0.5,
            "curvature 0 moved the spot to {at0}"
        );
        // …and with curvature > 0 it moves outward (the faceplate magnifies at the edge).
        let moved = at_c - at0;
        assert!(
            moved >= 2.0,
            "curvature must move the spot outward, moved {moved} px"
        );
        // Sanity: the shift matches u·(1 + c·u²) − u in pixels.
        let u = 2.0 * px as f64 / denom - 1.0;
        let expect = 0.5 * denom * (u * (1.0 + 0.15 * u * u) - u);
        assert!(
            (moved - expect).abs() <= 1.5,
            "moved {moved} px, expected {expect}"
        );
    }

    #[test]
    fn crt_vignette_dims_corners() {
        let res = 512u32;
        let e = vec![0.2f64; (res * res) as usize]; // flat field: the ratio is the vignette
        let l = CrtLook {
            res,
            graticule: None,
            glass: 0.0,
            bloom: 0.0,
            halo: 0.0,
            curvature: 0.0,
            corner_radius: 0.0,
            ..CrtLook::default()
        };
        let img = l.render(&e);
        let centre = pixel(&img, res, res / 2, res / 2)[1] as f64 / 255.0;
        let corner = pixel(&img, res, 485, 26)[1] as f64 / 255.0; // u = v ≈ 0.898
        let ratio = srgb_decode(corner) / srgb_decode(centre);
        let limit = 1.0 - 0.5 * l.vignette;
        assert!(
            ratio <= limit,
            "corner/centre {ratio:.3} must be ≤ {limit:.3} (vignette {})",
            l.vignette
        );
        // …and the corner is really dimmer, not merely equal by rounding.
        assert!(ratio < 0.95, "corner {ratio:.3}");
    }

    #[test]
    fn crt_bad_energy_does_not_panic() {
        let l = CrtLook {
            res: 64,
            ..CrtLook::default()
        };
        let mut e = vec![0.0f64; 64 * 64];
        e[0] = f64::NAN;
        e[1] = f64::INFINITY;
        e[2] = -5.0;
        assert_eq!(l.render(&e).len(), 3 * 64 * 64);
        // A wrong-length buffer renders the background instead of panicking.
        let img = l.render(&[1.0, 2.0, 3.0]);
        assert_eq!(img.len(), 3 * 64 * 64);
        let bare = CrtLook {
            res: 64,
            graticule: None,
            ..CrtLook::default()
        };
        assert!(max_channel(&bare.render(&[1.0, 2.0, 3.0])) <= 16);
        // Degenerate look parameters must not panic either.
        let odd = CrtLook {
            res: 8,
            bloom_sigma: f64::NAN,
            halo_sigma: f64::NAN,
            curvature: f64::NAN,
            vignette: f64::NAN,
            corner_radius: f64::NAN,
            glass: f64::NAN,
            exposure: f64::NAN,
            ..CrtLook::default()
        };
        assert_eq!(odd.render(&vec![0.0; 64]).len(), 3 * 64);
    }

    /// Calibration: 1024², 1600 samples of a unit circle (energy 1.0 per sample, ~1 px wide)
    /// must peak at 225–250/255 with < 1 % clipped pixels. Prints the measured numbers.
    #[test]
    fn crt_exposure_calibration() {
        let res = 1024u32;
        let pts: Vec<(f64, f64)> = (0..1600)
            .map(|i| {
                let a = std::f64::consts::TAU * i as f64 / 1600.0;
                (0.8 * a.cos(), 0.8 * a.sin())
            })
            .collect();
        let e = splat_polyline(res, &pts, 1.0);
        let l = CrtLook::default();
        let t0 = std::time::Instant::now();
        let img = l.render(&e);
        let ms = t0.elapsed().as_secs_f64() * 1e3;

        let max = max_channel(&img);
        let clipped = img
            .chunks_exact(3)
            .filter(|p| p.iter().any(|&v| v == 255))
            .count();
        let frac = clipped as f64 / (res as f64 * res as f64);
        println!(
            "crt: {res}x{res}, 1600 samples: max channel {max}/255, {:.4} % clipped, {ms:.1} ms",
            frac * 100.0
        );
        assert!(
            (225..=250).contains(&max),
            "max channel {max} outside 225..250"
        );
        assert!(frac < 0.01, "clipped {:.4} %", frac * 100.0);
    }

    // ---- the shared tone map (issue #48) ---------------------------------------------------

    /// The table reproduces the direct `f64` exponential to ≤ 1e-7 over the whole domain.
    #[test]
    fn tonemap_matches_the_direct_exp_formula() {
        // 2^21 samples of L ∈ [0, 64]: many per 4.88e-4 table step, so every interpolation
        // interval — the first one, where `|t″| = 1`, included — is sampled densely.
        const N: u32 = 1 << 21;
        let mut max_err = 0.0f64;
        let mut at = 0.0f64;
        let mut prev = -1.0f32;
        for i in 0..=N {
            let l = 64.0 * f64::from(i) / f64::from(N);
            let want = 1.0 - (-l).exp();
            let got = tonemap(l);
            let err = (f64::from(got) - want).abs();
            if err > max_err {
                max_err = err;
                at = l;
            }
            assert!(got >= prev, "tonemap is not monotone at L = {l}");
            prev = got;
        }
        println!("tonemap: max |Δ| {max_err:e} at L = {at} vs the direct f64 exp");
        assert!(
            max_err <= 1e-7,
            "max |Δ| {max_err:e} at L = {at} exceeds 1e-7"
        );
    }

    /// `1 − e^{−L}` floors at 0 for non-positive `L` and saturates at 1.0 from `L = 32`, matching
    /// the f32 result of the direct formula on both ends.
    #[test]
    fn tonemap_floors_and_saturates() {
        for &l in &[0.0, -0.0, -1e-9, -1.0, -1e9, f64::NAN, f64::NEG_INFINITY] {
            assert_eq!(tonemap(l), 0.0, "L = {l} must map to 0");
        }
        for &l in &[32.0, 32.5, 64.0, 1e6, f64::INFINITY] {
            assert_eq!(tonemap(l), 1.0, "L = {l} must saturate to 1.0");
        }
        // Approaching the clamp the table is already at the direct formula's f32 value.
        for &l in &[1.0f64, 5.0, 10.0, 17.0, 22.0, 31.9] {
            let want = (1.0 - (-l).exp()) as f32;
            assert_eq!(tonemap(l), want, "L = {l}");
        }
    }

    // ---- platform-pinned lookup tables (issue #46) -----------------------------------------

    /// FNV-1a 64 of `bytes`: a dependency-free content pin for a lookup table.
    fn fnv1a64(bytes: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }

    /// Both tables are built from [`crate::detmath`] (IEEE basic ops, no libm), so this hash
    /// is the same on the Ubuntu and Windows runners the repo gates on. A libm-built table
    /// would make the 8-bit golden rasters platform-dependent at a rounding boundary; the
    /// pin catches any change to the table (a different `exp`/`pow`, a step count, a
    /// constant) here instead of as an unexplained golden diff on another OS.
    #[test]
    fn issue_46_tonemap_lut_is_byte_pinned() {
        let t = tonemap_lut();
        assert_eq!(t[0], 0.0, "L = 0 maps to 0");
        assert_eq!(t[TONEMAP_LUT_N], 1.0, "L = 32 saturates to 1.0");
        let mut bytes = Vec::with_capacity(t.len() * 4);
        for v in t.iter() {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            fnv1a64(&bytes),
            0x389f_5f15_1c1e_a817,
            "the tone-map table changed: re-check the golden rasters before re-pinning"
        );
    }

    /// Same pin for the 8-bit sRGB encode table (`round(255 · srgb_encode(i/65535))`).
    #[test]
    fn issue_46_srgb_lut_is_byte_pinned() {
        let t = srgb_lut();
        assert_eq!(t[0], 0, "linear 0 encodes to byte 0");
        assert_eq!(t[SRGB_LUT_N - 1], 255, "linear 1 encodes to byte 255");
        assert_eq!(
            fnv1a64(t),
            0x8c01_7252_713a_a969,
            "the sRGB encode table changed: re-check the golden rasters before re-pinning"
        );
    }

    // ---- reuse of the composite planes (issue #51) -----------------------------------------

    /// A closed, slightly lopsided curve: enough structure that the warp, graticule, bloom and
    /// halation all have something to do.
    fn test_curve() -> Vec<(f64, f64)> {
        (0..96)
            .map(|i| {
                let a = std::f64::consts::TAU * i as f64 / 96.0;
                (0.75 * a.cos(), 0.55 * a.sin() + 0.1 * (3.0 * a).sin())
            })
            .collect()
    }

    /// `render_with_into` + a scratch is byte-identical to `render_with` (thread-local scratch)
    /// and to `render` (fresh tables), for two looks (bloom + halo on / off) at 256² and 512²
    /// over 3 frames each, and a reused scratch does not change a byte.
    #[test]
    fn issue_51_render_with_into_matches_render_with() {
        let curve = test_curve();
        for res in [256u32, 512u32] {
            let looks = [
                CrtLook {
                    res,
                    ..CrtLook::default()
                },
                // Spread off: the two blur stages take their early exits.
                CrtLook {
                    res,
                    bloom: 0.0,
                    halo: 0.0,
                    ..CrtLook::default()
                },
            ];
            for (li, look) in looks.iter().enumerate() {
                let tables = CrtTables::build(look);
                let mut scratch = CrtScratch::new();
                let mut out = Vec::new();
                for f in 0..3 {
                    let energy = splat_polyline(res, &curve, 1.0 + f as f64);
                    // A dirty buffer must not leak into the image.
                    out.clear();
                    out.resize(16, 0xAB);
                    look.render_with_into(&tables, &energy, &mut out, &mut scratch);
                    assert_eq!(out.len(), 3 * (res * res) as usize);
                    let want = look.render_with(&tables, &energy);
                    assert_eq!(
                        out, want,
                        "look {li} res {res} frame {f}: render_with_into vs render_with"
                    );
                    let via_render = look.render(&energy);
                    assert_eq!(
                        out, via_render,
                        "look {li} res {res} frame {f}: render_with_into vs render (fresh tables)"
                    );
                }
            }
        }
    }

    /// A scratch is sized once per resolution: the same-resolution frames keep the output
    /// pointer, its capacity and every plane length, and `grows()` stays at 1; a resolution
    /// change bumps it exactly once.
    #[test]
    fn issue_51_scratch_is_reused_across_frames() {
        let curve = test_curve();
        let res = 256u32;
        let look = CrtLook {
            res,
            ..CrtLook::default()
        };
        let tables = CrtTables::build(&look);
        let mut scratch = CrtScratch::new();
        assert_eq!(scratch.res(), None, "a new scratch holds no planes");
        assert_eq!(scratch.grows(), 0);

        let mut out = Vec::new();
        look.render_with_into(
            &tables,
            &splat_polyline(res, &curve, 1.0),
            &mut out,
            &mut scratch,
        );
        assert_eq!(scratch.res(), Some(res));
        assert_eq!(scratch.grows(), 1, "the first frame sizes the planes once");
        let ptr = out.as_ptr();
        let cap = out.capacity();
        let lens = (
            scratch.lum.len(),
            scratch.bloom_a.len(),
            scratch.bloom_b.len(),
            scratch.halo_small.len(),
            scratch.halo_tmp.len(),
            scratch.halo_blur.len(),
        );

        for f in 1..4 {
            look.render_with_into(
                &tables,
                &splat_polyline(res, &curve, 1.0 + f as f64),
                &mut out,
                &mut scratch,
            );
            assert_eq!(out.as_ptr(), ptr, "frame {f} reallocated the out buffer");
            assert_eq!(out.capacity(), cap, "frame {f} grew the out buffer");
            assert_eq!(scratch.grows(), 1, "frame {f} resized the scratch");
            assert_eq!(
                (
                    scratch.lum.len(),
                    scratch.bloom_a.len(),
                    scratch.bloom_b.len(),
                    scratch.halo_small.len(),
                    scratch.halo_tmp.len(),
                    scratch.halo_blur.len(),
                ),
                lens,
                "frame {f} resized a plane"
            );
        }

        // A new resolution re-sizes every plane, exactly once more.
        let res2 = 512u32;
        let look2 = CrtLook {
            res: res2,
            ..CrtLook::default()
        };
        let tables2 = CrtTables::build(&look2);
        look2.render_with_into(
            &tables2,
            &splat_polyline(res2, &curve, 2.0),
            &mut out,
            &mut scratch,
        );
        assert_eq!(scratch.res(), Some(res2));
        assert_eq!(scratch.grows(), 2, "a resolution change resizes once");
        assert_eq!(out.len(), 3 * (res2 * res2) as usize);
        assert_eq!(scratch.lum.len(), (res2 * res2) as usize + 1);
        assert_eq!(scratch.halo_small.len(), (res2 as usize).div_ceil(8).pow(2));
        // …and only once: the next frame at that resolution is steady state again.
        look2.render_with_into(
            &tables2,
            &splat_polyline(res2, &curve, 3.0),
            &mut out,
            &mut scratch,
        );
        assert_eq!(scratch.grows(), 2);
    }

    // ---- reuse of the band workers (issue #56) ---------------------------------------------

    /// Issue #56: a frame's composite runs its banded stages inside **one** `thread::scope`, so
    /// the per-band packet allocations stop scaling with the number of passes. After a warm-up
    /// frame a second `render_with_into` at the same resolution
    /// - does not re-size the scratch (`grows()` unchanged),
    /// - allocates only the scope and its `threads - 1` spawned workers (measured here, not
    /// assumed: a test-only counting allocator counts the calling thread's blocks), and
    /// - still produces the byte-identical frame over three consecutive frames.
    #[test]
    fn issue_56_render_with_into_does_not_allocate_per_band() {
        let curve = test_curve();
        for res in [256u32, 512u32] {
            let look = CrtLook {
                res,
                ..CrtLook::default()
            };
            let tables = CrtTables::build(&look);
            let mut scratch = CrtScratch::new();
            let mut out = Vec::new();
            let energy = splat_polyline(res, &curve, 1.0);
            // Warm-up: sizes the planes, the kernels, the barrier and the output buffer.
            look.render_with_into(&tables, &energy, &mut out, &mut scratch);
            let grows = scratch.grows();
            let workers = workers_for(res as usize, 192) as u64;
            // What the scope and its band workers cost on this box right now (measured).
            let budget = crate::test_alloc::scope_cost(workers);

            // Measured frame: identical geometry, so nothing may be allocated for the bands.
            let (blocks, bytes) = crate::test_alloc::count(|| {
                look.render_with_into(&tables, &energy, &mut out, &mut scratch);
            });
            println!(
                "render_with_into {res}²: {blocks} blocks / {bytes} B per frame \
                 ({workers} band workers, one scope = {budget} blocks)"
            );
            assert_eq!(
                scratch.grows(),
                grows,
                "{res}²: a steady-state frame resized the scratch"
            );
            assert!(
                blocks <= budget + 1,
                "{res}²: {blocks} blocks/frame > {budget} + 1 (one scope + {workers} band \
                 workers, measured) — the composite is still spawning per pass, not per frame"
            );

            // …and the reuse still renders the same bytes, frame after frame.
            for f in 0..3 {
                let energy = splat_polyline(res, &curve, 1.0 + f as f64);
                look.render_with_into(&tables, &energy, &mut out, &mut scratch);
                let want = look.render_with(&tables, &energy);
                assert_eq!(
                    out, want,
                    "{res}² frame {f}: render_with_into vs render_with after the pooled stages"
                );
            }
            assert_eq!(scratch.grows(), grows, "{res}²: the extra frames resized");
        }
    }

    // ---- the cache key carries the blur sigmas (issue #75) --------------------------------

    /// Issue #75: `CrtTables` bakes the gather grids (÷2 bloom, ÷8 halation) and those are fixed
    /// whatever σ says, so the tables are correct only while the σ they were built under still
    /// picks the same grid. `matches` keyed the geometry but not the two sigmas, so a look
    /// carrying its own σ reused tables built for the default one.
    #[test]
    fn issue_75_tables_key_the_blur_sigmas() {
        let look = CrtLook {
            res: 512,
            ..CrtLook::default()
        };
        let tables = CrtTables::build(&look);
        assert!(
            tables.matches(&look),
            "the look the tables were built for must match"
        );
        // What is applied per frame from `CrtLook` still reuses them: the geometry did not move.
        let per_frame = CrtLook {
            exposure: look.exposure * 2.0,
            bloom: 0.10,
            halo: 0.01,
            glass: 0.02,
            highlight_desat: 0.10,
            ..look.clone()
        };
        assert!(
            tables.matches(&per_frame),
            "exposure/bloom/halo/glass are per-frame and must not invalidate the tables"
        );

        // A σ that moves the bloom grid at this raster (1.79 px ÷1 → 3.07 px ÷2) is a new table.
        let mut wider_bloom = look.clone();
        wider_bloom.bloom_sigma = 0.006;
        assert_ne!(
            bloom_grid_factor(wider_bloom.bloom_sigma * 512.0),
            bloom_grid_factor(look.bloom_sigma * 512.0),
            "the σ below must cross the ÷2 bloom grid threshold for the test to mean anything"
        );
        assert!(
            !tables.matches(&wider_bloom),
            "a bloom σ on the other grid reused the tables built for the default σ"
        );
        let mut wider_halo = look.clone();
        wider_halo.halo_sigma = 0.08;
        assert!(
            !tables.matches(&wider_halo),
            "a halation σ change reused the tables (the ÷8 taps are built for the default σ)"
        );
        // A non-finite σ sanitises to "off", exactly as `render_with_into` reads it, so it keys as
        // 0 — and therefore does *not* match the default look's σ.
        let poisoned = CrtLook {
            bloom_sigma: f64::NAN,
            halo_sigma: f64::NAN,
            ..look.clone()
        };
        assert!(
            !tables.matches(&poisoned),
            "a NaN σ must not match a finite one"
        );

        // And the picture follows the key: the wider-σ look rendered through the stale tables is
        // the fresh build's frame (render_with_into re-checks `matches`), and differs from the
        // default-σ frame — i.e. the mismatch `matches` used to hide was a real pixel change.
        let energy = splat_polyline(512, &test_curve(), 1.0);
        let mut base = Vec::new();
        let mut base_scratch = CrtScratch::new();
        look.render_with_into(&tables, &energy, &mut base, &mut base_scratch);
        let mut reused = Vec::new();
        let mut reused_scratch = CrtScratch::new();
        wider_bloom.render_with_into(&tables, &energy, &mut reused, &mut reused_scratch);
        let fresh = CrtTables::build(&wider_bloom);
        let mut want = Vec::new();
        let mut want_scratch = CrtScratch::new();
        wider_bloom.render_with_into(&fresh, &energy, &mut want, &mut want_scratch);
        assert_eq!(
            reused, want,
            "render_with_into must rebuild for the wider σ instead of gathering the ÷1 bloom"
        );
        assert_ne!(
            base, reused,
            "a σ that crosses the bloom grid must change the frame, or the key is moot"
        );
    }
}
