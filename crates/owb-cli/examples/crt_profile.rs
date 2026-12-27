//! `crt_profile` — CPU profile of the 1024² photoreal CRT pipeline (owb-sim `CrtLook`).
//!
//! ```text
//! cargo run --release -p owb-cli --example crt_profile -- [--res 1024] [--reps 5] [--quick]
//! ```
//!
//! What it measures, all on a real frame (Hershey "HELLO" scanned at 96 kHz / 60 fps,
//! 8 frames accumulated on the phosphor, `CrtLook::default()`):
//!
//! * the frame pipeline split: analog chain → beam deposit/decay → CRT composite, with the
//! beam timed both on a fresh sim (first-touch page faults included) and on a warm
//! persistent sim (the steady-state cost);
//! * the composite stages S1..S5 from an **instrumented replica** of `CrtLook::render`
//! that is byte-compared against the library output (so the numbers belong to the
//! real algorithm, not to an approximation of it);
//! * the S5 per-pixel loop split by difference (graticule, bilinear sample, corner mask,
//! sRGB encode, remainder) using flag variants of the same loop;
//! * micro-benchmarks of the primitives the stages call (exp, powf, hypot, bilinear,
//! graticule, rounded rect, separable blur) — ns per operation;
//! * allocation counts and bytes per render (counting global allocator);
//! * resolution scaling 256² … 2048² (time per stage and per pixel);
//! * PNG and JPEG-85 encode time (the two output paths of `owb render` / `owb view`).
//!
//! Nothing here changes the library; the replica is a copy of the pipeline in
//! `crates/owb-sim/src/crt.rs` with `Instant` probes between stages.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use owb_core::geo::Geo;
use owb_geom::fit::fit;
use owb_import::text::hershey;
use owb_import::ImportOptions;
use owb_scan::{scan_frame, ScanParams};
use owb_sim::phosphor::linear_srgb;
use owb_sim::{CrtLook, CrtTables, Graticule, ScopeProfile, ScopeSim, Xy};

// ---------------------------------------------------------------------------------------
// Counting global allocator (per-thread counters would need TLS; single-threaded here)
// ---------------------------------------------------------------------------------------

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(l.size(), Ordering::Relaxed);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(new_size, Ordering::Relaxed);
        System.realloc(p, l, new_size)
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn alloc_snapshot() -> (usize, usize) {
    (
        ALLOCS.load(Ordering::Relaxed),
        BYTES.load(Ordering::Relaxed),
    )
}

fn count_allocs<T>(f: impl FnOnce() -> T) -> (T, usize, usize) {
    let (a0, b0) = alloc_snapshot();
    let out = f();
    let (a1, b1) = alloc_snapshot();
    (out, a1 - a0, b1 - b0)
}

// ---------------------------------------------------------------------------------------
// Instrumented replica of crt.rs (verbatim arithmetic, Instant probes between stages)
// ---------------------------------------------------------------------------------------

mod replica {
    use super::*;

    pub const DEFAULT_EXPOSURE: f64 = 3.6;
    const LINE_HALF_W_PX: f64 = 0.5;
    const TICK_HALF: f64 = 0.01;

    #[derive(Default, Clone, Copy)]
    pub struct Stages {
        pub s1_lum_ms: f64,
        pub s2_bloom_ms: f64,
        pub s3_halo_ms: f64,
        pub s4_tonemap_ms: f64,
        pub s5_loop_ms: f64,
    }

    #[inline]
    fn sane(v: f64, fallback: f64) -> f64 {
        if v.is_finite() {
            v.max(0.0)
        } else {
            fallback
        }
    }

    #[inline]
    fn line_aa(dist_px: f64) -> f64 {
        (0.5 + LINE_HALF_W_PX - dist_px.abs()).clamp(0.0, 1.0)
    }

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
        let step_x = 2.0 / dx;
        let step_y = 1.6 / dy;
        let mut cov = 0.0;

        let i = ((u + 1.0) / step_x).round();
        if (0.0..=dx).contains(&i) {
            let x = -1.0 + i * step_x;
            let along = ((0.8 - v.abs()) / px_frame + 0.5).clamp(0.0, 1.0);
            cov += line_aa((u - x).abs() / px_frame) * along;
        }
        let j = ((v + 0.8) / step_y).round();
        if (0.0..=dy).contains(&j) {
            let y = -0.8 + j * step_y;
            cov += line_aa((v - y).abs() / px_frame);
        }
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

    fn rounded_rect(u: f64, v: f64, radius: f64, px_frame: f64) -> f64 {
        let r = radius.clamp(0.0, 0.999);
        let qx = u.abs() - (1.0 - r);
        let qy = v.abs() - (1.0 - r);
        let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
        (0.5 - d / px_frame).clamp(0.0, 1.0)
    }

    fn sample_bilinear(plane: &[f64], res: usize, x: f64, y: f64, denom: f64) -> f64 {
        let fx = ((x + 1.0) * 0.5 * denom).clamp(0.0, denom);
        let fy = ((1.0 - y) * 0.5 * denom).clamp(0.0, denom);
        let x0 = (fx.floor() as usize).min(res - 1);
        let y0 = (fy.floor() as usize).min(res - 1);
        let x1 = (x0 + 1).min(res - 1);
        let y1 = (y0 + 1).min(res - 1);
        let tx = fx - x0 as f64;
        let ty = fy - y0 as f64;
        let a = plane[y0 * res + x0] * (1.0 - tx) + plane[y0 * res + x1] * tx;
        let b = plane[y1 * res + x0] * (1.0 - tx) + plane[y1 * res + x1] * tx;
        a * (1.0 - ty) + b * ty
    }

    fn gaussian_kernel(sigma_px: f64, max_radius: usize) -> Vec<f64> {
        let sigma = sigma_px.max(1e-6);
        let radius = ((3.0 * sigma).ceil() as usize).clamp(1, max_radius.max(1));
        let mut k = vec![0.0f64; 2 * radius + 1];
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
        k
    }

    fn blur_separable(src: &[f64], dst: &mut [f64], tmp: &mut [f64], res: usize, sigma_px: f64) {
        let k = gaussian_kernel(sigma_px, res);
        let r = (k.len() / 2) as isize;
        let last = res as isize - 1;
        for y in 0..res {
            let row = y * res;
            for x in 0..res {
                let mut acc = 0.0;
                for (j, &w) in k.iter().enumerate() {
                    let sx = (x as isize + j as isize - r).clamp(0, last) as usize;
                    acc += src[row + sx] * w;
                }
                tmp[row + x] = acc;
            }
        }
        for y in 0..res {
            for x in 0..res {
                let mut acc = 0.0;
                for (j, &w) in k.iter().enumerate() {
                    let sy = (y as isize + j as isize - r).clamp(0, last) as usize;
                    acc += tmp[sy * res + x] * w;
                }
                dst[y * res + x] = acc;
            }
        }
    }

    fn downsample8(src: &[f64], res: usize) -> (Vec<f64>, usize) {
        let m = res.div_ceil(8).max(1);
        let mut acc = vec![0.0f64; m * m];
        let mut cnt = vec![0.0f64; m * m];
        for y in 0..res {
            let cy = y / 8;
            for x in 0..res {
                let idx = cy * m + x / 8;
                acc[idx] += src[y * res + x];
                cnt[idx] += 1.0;
            }
        }
        for (a, c) in acc.iter_mut().zip(cnt.iter()) {
            *a = if *c > 0.0 { *a / *c } else { 0.0 };
        }
        (acc, m)
    }

    fn upsample_add(small: &[f64], m: usize, dst: &mut [f64], res: usize, gain: f64) {
        let last = m.saturating_sub(1) as f64;
        for y in 0..res {
            let sy = ((y as f64 + 0.5) / 8.0 - 0.5).clamp(0.0, last);
            let y0 = sy.floor() as usize;
            let y1 = (y0 + 1).min(m - 1);
            let ty = sy - y0 as f64;
            for x in 0..res {
                let sx = ((x as f64 + 0.5) / 8.0 - 0.5).clamp(0.0, last);
                let x0 = sx.floor() as usize;
                let x1 = (x0 + 1).min(m - 1);
                let tx = sx - x0 as f64;
                let a = small[y0 * m + x0] * (1.0 - tx) + small[y0 * m + x1] * tx;
                let b = small[y1 * m + x0] * (1.0 - tx) + small[y1 * m + x1] * tx;
                dst[y * res + x] += gain * (a * (1.0 - ty) + b * ty);
            }
        }
    }

    /// Phosphor chroma, same as `CrtLook::chroma`.
    pub fn chroma(phosphor: Xy) -> [f64; 3] {
        let lin = linear_srgb(phosphor);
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

    #[derive(Clone, Copy, PartialEq)]
    pub enum Variant {
        Full,
        NoGraticule,
        NoSample,
        NoMask,
        LinearEncode,
    }

    /// Composite stage S5 with flags (identical arithmetic to `CrtLook::render` when Full).
    pub fn composite(look: &CrtLook, lum: &[f64], chroma: [f64; 3], variant: Variant) -> Vec<u8> {
        let res = look.res.max(1) as usize;
        let n = res * res;
        let mut out = vec![0u8; 3 * n];
        let desat_gain = sane(look.highlight_desat, 0.0).clamp(0.0, 1.0);
        let vignette = sane(look.vignette, 0.0).clamp(0.0, 1.0);
        let curvature = sane(look.curvature, 0.0).clamp(0.0, 8.0);
        let corner_radius = sane(look.corner_radius, 0.0).clamp(0.0, 0.999);
        let glass = sane(look.glass, 0.0);
        let denom = (res - 1).max(1) as f64;
        let px_frame = 2.0 / denom;

        for iy in 0..res {
            let v = if res > 1 {
                1.0 - 2.0 * iy as f64 / denom
            } else {
                0.0
            };
            for ix in 0..res {
                let u = if res > 1 {
                    2.0 * ix as f64 / denom - 1.0
                } else {
                    0.0
                };
                let r2 = u * u + v * v;
                let s = 1.0 + curvature * r2;
                let (sx, sy) = (u / s, v / s);
                let inside = sx >= -1.0 && sx <= 1.0 && sy >= -1.0 && sy <= 1.0;
                let t = if inside && variant != Variant::NoSample {
                    sample_bilinear(lum, res, sx, sy, denom)
                } else {
                    0.0
                };
                let g = match &look.graticule {
                    Some(gr) if inside && variant != Variant::NoGraticule => {
                        graticule_lum(gr, sx, sy, px_frame)
                    }
                    _ => 0.0,
                };
                let veil = (1.0 - vignette * r2 * 0.5).clamp(0.0, 1.0)
                    * if variant == Variant::NoMask {
                        1.0
                    } else {
                        rounded_rect(u, v, corner_radius, px_frame)
                    };
                let hot = (desat_gain * t * t).clamp(0.0, 1.0);
                let base = 3 * (iy * res + ix);
                for (k, &ck) in chroma.iter().enumerate() {
                    let c_hot = ck * (1.0 - hot) + hot;
                    let lin = (t * c_hot + g * ck + glass * ck) * veil;
                    let byte = if variant == Variant::LinearEncode {
                        (lin.clamp(0.0, 1.0) * 255.0).round()
                    } else {
                        (owb_sim::phosphor::srgb_encode(lin) * 255.0).round()
                    };
                    out[base + k] = byte.clamp(0.0, 255.0) as u8;
                }
            }
        }
        out
    }

    /// The whole composite with stage probes; byte-identical to `CrtLook::render`.
    pub fn render_staged(look: &CrtLook, energy: &[f64], st: &mut Stages) -> Vec<u8> {
        let res = look.res.max(1) as usize;
        let n = res * res;
        let exposure = sane(look.exposure, DEFAULT_EXPOSURE);
        let bloom = sane(look.bloom, 0.0);
        let bloom_sigma = sane(look.bloom_sigma, 0.0);
        let halo = sane(look.halo, 0.0);
        let halo_sigma = sane(look.halo_sigma, 0.0);
        let chroma = chroma(look.phosphor);
        let valid = energy.len() == n;

        let t = Instant::now();
        let mut lum = vec![0.0f64; n];
        if valid {
            for (dst, &e) in lum.iter_mut().zip(energy.iter()) {
                *dst = if e.is_finite() {
                    e.max(0.0) * exposure
                } else {
                    0.0
                };
            }
        }
        st.s1_lum_ms += t.elapsed().as_secs_f64() * 1e3;

        let t = Instant::now();
        if bloom > 0.0 && bloom_sigma > 0.0 {
            let mut scratch = vec![0.0f64; n];
            let mut blurred = vec![0.0f64; n];
            blur_separable(
                &lum,
                &mut blurred,
                &mut scratch,
                res,
                bloom_sigma * res as f64,
            );
            for (l, b) in lum.iter_mut().zip(blurred.iter()) {
                *l += bloom * b;
            }
        }
        st.s2_bloom_ms += t.elapsed().as_secs_f64() * 1e3;

        let t = Instant::now();
        if halo > 0.0 && halo_sigma > 0.0 {
            let (mut small, m) = downsample8(&lum, res);
            let mut scratch = vec![0.0f64; m * m];
            let mut blurred = vec![0.0f64; m * m];
            blur_separable(&small, &mut blurred, &mut scratch, m, halo_sigma * m as f64);
            std::mem::swap(&mut small, &mut blurred);
            upsample_add(&small, m, &mut lum, res, halo);
        }
        st.s3_halo_ms += t.elapsed().as_secs_f64() * 1e3;

        let t = Instant::now();
        for l in lum.iter_mut() {
            *l = 1.0 - (-*l).exp();
        }
        st.s4_tonemap_ms += t.elapsed().as_secs_f64() * 1e3;

        let t = Instant::now();
        let out = composite(look, &lum, chroma, Variant::Full);
        st.s5_loop_ms += t.elapsed().as_secs_f64() * 1e3;
        out
    }
}

// ---------------------------------------------------------------------------------------
// Timing helpers
// ---------------------------------------------------------------------------------------

fn median_ms(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}
fn mean_ms(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len().max(1) as f64
}
fn min_ms(v: &[f64]) -> f64 {
    v.iter().cloned().fold(f64::INFINITY, f64::min)
}

fn bench<F: FnMut() -> R, R>(reps: usize, mut f: F) -> Vec<f64> {
    let mut out = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t = Instant::now();
        let r = f();
        let d = t.elapsed();
        std::hint::black_box(&r);
        drop(r);
        out.push(d.as_secs_f64() * 1e3);
    }
    out
}

fn ns_per<F: FnMut() -> R, R>(n: usize, reps: usize, mut f: F) -> f64 {
    let mut best = f64::INFINITY;
    for _ in 0..reps {
        let t = Instant::now();
        let r = f();
        let d = t.elapsed().as_secs_f64();
        std::hint::black_box(&r);
        drop(r);
        best = best.min(d);
    }
    best * 1e9 / n as f64
}

// ---------------------------------------------------------------------------------------
// Frame construction
// ---------------------------------------------------------------------------------------

fn to_screen(geo: &Geo) -> Geo {
    let mut out = geo.clone();
    for stroke in &mut out.strokes {
        for p in &mut stroke.pts {
            p[1] = -p[1];
        }
    }
    out.bump();
    out
}

fn build_frame(res: u32) -> (owb_core::frame::Frame, ScopeProfile) {
    let fs = 96_000.0;
    let fps = 60.0;
    let n = (fs / fps) as u32;
    let geo = hershey("HELLO", &ImportOptions::default()).expect("lay out text");
    let fitted = to_screen(&fit(&geo, 0.08));
    let params = ScanParams::new(n, fs);
    let mut profile = ScopeProfile::ideal_dc();
    profile.res = res;
    profile.fs = fs;
    (scan_frame(&fitted, &params, 0, 0), profile)
}

/// Accumulate the beam over `frames` frames and return the energy plane (copy).
fn energy_plane(res: u32, frames: usize) -> (Vec<f64>, ScopeProfile) {
    let fs = 96_000.0;
    let fps = 60.0;
    let n = (fs / fps) as u32;
    let geo = hershey("HELLO", &ImportOptions::default()).expect("lay out text");
    let fitted = to_screen(&fit(&geo, 0.08));
    let params = ScanParams::new(n, fs);
    let mut profile = ScopeProfile::ideal_dc();
    profile.res = res;
    profile.fs = fs;
    let look = CrtLook {
        res,
        ..CrtLook::default()
    };
    let mut sim = ScopeSim::with_look(&profile, look);
    for k in 0..frames as u64 {
        let frame = scan_frame(&fitted, &params, k, 0);
        let _ = sim.render_rgb(&frame);
    }
    (sim.beam.energy().to_vec(), profile)
}

fn jpeg_encode(res: u32, rgb: &[u8], quality: u8) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode(rgb, res, res, image::ExtendedColorType::Rgb8)
        .expect("jpeg encode");
    buf
}

/// Largest absolute byte difference and the number of differing bytes between two RGB images.
fn max_abs_diff(a: &[u8], b: &[u8]) -> (u8, usize) {
    let mut max_d = 0u8;
    let mut n = 0usize;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let d = x.abs_diff(y);
        if d > 0 {
            n += 1;
            max_d = max_d.max(d);
        }
    }
    (max_d, n)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut res: u32 = 1024;
    let mut reps: usize = 5;
    let mut quick = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--res" => res = args.next().and_then(|s| s.parse().ok()).unwrap_or(1024),
            "--reps" => reps = args.next().and_then(|s| s.parse().ok()).unwrap_or(5),
            "--quick" => quick = true,
            other => eprintln!("ignoring unknown arg {other}"),
        }
    }
    if quick {
        reps = reps.min(3);
    }

    let look = CrtLook {
        res,
        ..CrtLook::default()
    };
    let (energy, profile) = energy_plane(res, 8);
    let e_sum: f64 = energy.iter().sum();
    let e_max = energy.iter().cloned().fold(0.0f64, f64::max);
    println!(
        "frame: HELLO, 8 frames @ 96 kHz/60 fps (n=1600), res {res}², energy sum {e_sum:.1}, max {e_max:.3}\n"
    );

    // ---- library vs replica -------------------------------------------------------------
    let lib = look.render(&energy);
    let mut st = replica::Stages::default();
    let rep = replica::render_staged(&look, &energy, &mut st);
    // The replica is the pre-optimisation arithmetic (full-res f64 bloom, per-pixel
    // graticule/gather/hypot/powf). The optimised render hoists the look-constant per-pixel
    // work into tables, blurs the bloom in f32 on a half-res grid and looks the sRGB byte up
    // in a 65 536-entry table, so it must stay within a couple of LSB of the replica.
    let (max_d, n_diff) = max_abs_diff(&lib, &rep);
    println!(
        "optimised render vs pre-optimisation replica: max |Δ| = {max_d} LSB, {n_diff} of {} bytes differ\n",
        lib.len()
    );
    let chroma = replica::chroma(look.phosphor);

    // Warm-up: the first renders of a process pay page faults and a cold turbo ramp
    // (measured 35-40 % slower); every timed number below is taken after this.
    for _ in 0..3 {
        std::hint::black_box(look.render(&energy));
    }

    // ---- optimised path: cached per-pixel tables + sRGB LUT ------------------------------
    // `CrtLook::render` builds the tables on every call; a caller that renders many frames
    // with one look (ScopeSim, `owb view`, the GUI) builds them once and calls `render_with`.
    let mut build_times = Vec::new();
    let mut cached_times = Vec::new();
    for _ in 0..reps {
        let t = Instant::now();
        let tb = CrtTables::build(&look);
        build_times.push(t.elapsed().as_secs_f64() * 1e3);
        std::hint::black_box(&tb);
        let t = Instant::now();
        let out = look.render_with(&tb, &energy);
        cached_times.push(t.elapsed().as_secs_f64() * 1e3);
        std::hint::black_box(&out);
    }
    println!(
        "== optimised path ({res}², {reps} reps, min) ==\n| step | ms |\n|---|---:|\n| CrtTables::build (once per look) | {:.1} |\n| CrtLook::render_with (cached tables) | {:.1} |\n",
        min_ms(&build_times),
        min_ms(&cached_times),
    );

    // ---- full composite + stage breakdown ------------------------------------------------
    // Interleave the replica and the library in the same loop and report the MIN of each:
    // this i5-4570T (15 W) drifts 10-30 % under sustained load, so means smear the stages.
    let mut staged_times = Vec::new();
    let mut lib_times = Vec::new();
    let mut best_stages = replica::Stages::default();
    let mut best_total = f64::INFINITY;
    for _ in 0..reps {
        let mut s = replica::Stages::default();
        let t = Instant::now();
        let out = replica::render_staged(&look, &energy, &mut s);
        let d = t.elapsed().as_secs_f64() * 1e3;
        std::hint::black_box(&out);
        staged_times.push(d);
        if d < best_total {
            best_total = d;
            best_stages = s;
        }
        let t = Instant::now();
        let out = look.render(&energy);
        lib_times.push(t.elapsed().as_secs_f64() * 1e3);
        std::hint::black_box(&out);
    }
    let (s1, s2, s3, s4, s5) = (
        best_stages.s1_lum_ms,
        best_stages.s2_bloom_ms,
        best_stages.s3_halo_ms,
        best_stages.s4_tonemap_ms,
        best_stages.s5_loop_ms,
    );
    let staged_tot = best_total;
    println!(
        "== CrtLook::render, {res}², {reps} reps (interleaved with the library; min of reps) =="
    );
    println!(
        "library total: min {:.1} ms, median {:.1} ms, mean {:.1} ms",
        min_ms(&lib_times),
        median_ms(lib_times.clone()),
        mean_ms(&lib_times)
    );
    println!(
        "instrumented replica: min {:.1} ms (stage sum {:.1} ms)",
        staged_tot,
        s1 + s2 + s3 + s4 + s5
    );
    println!("\n| stage | ms (fastest rep) | % of total |");
    println!("|---|---:|---:|");
    let row =
        |name: &str, v: f64| println!("| {name} | {:.1} | {:.1} % |", v, 100.0 * v / staged_tot);
    row("S1 luminance (energy→lum, exposure)", s1);
    row("S2 bloom (σ = 0.0035·res, separable, 3 allocs)", s2);
    row("S3 halation (÷8 grid + upsample)", s3);
    row("S4 tone map (1 − e^−L, one exp/px)", s4);
    row("S5 composite loop (warp/sample/graticule/encode)", s5);
    println!("| **total** | **{:.1}** | 100.0 % |", staged_tot);
    println!();

    // ---- S5 differential sub-breakdown ---------------------------------------------------
    // The post-S4 plane: S1..S4 re-run once inline (same arithmetic as the replica), then
    // every variant of the composite loop reads it.
    let post_s4 = {
        let n = (res * res) as usize;
        let mut lum = vec![0.0f64; n];
        for (dst, &e) in lum.iter_mut().zip(energy.iter()) {
            *dst = if e.is_finite() {
                e.max(0.0) * look.exposure
            } else {
                0.0
            };
        }
        let resf = res as f64;
        // bloom
        {
            let sigma = look.bloom_sigma * resf;
            let mut scratch = vec![0.0f64; n];
            let mut blurred = vec![0.0f64; n];
            // call the same blur the replica uses via render_staged's module-private helpers:
            // replicate here with a small closure-based port.
            blur_into(&lum, &mut blurred, &mut scratch, res as usize, sigma);
            for (l, b) in lum.iter_mut().zip(blurred.iter()) {
                *l += look.bloom * b;
            }
        }
        // halo
        {
            let m = (res as usize).div_ceil(8).max(1);
            let mut small = vec![0.0f64; m * m];
            let mut cnt = vec![0.0f64; m * m];
            for y in 0..res as usize {
                for x in 0..res as usize {
                    small[(y / 8) * m + x / 8] += lum[y * res as usize + x];
                    cnt[(y / 8) * m + x / 8] += 1.0;
                }
            }
            for (a, c) in small.iter_mut().zip(cnt.iter()) {
                *a = if *c > 0.0 { *a / *c } else { 0.0 };
            }
            let mut scratch = vec![0.0f64; m * m];
            let mut blurred = vec![0.0f64; m * m];
            blur_into(
                &small,
                &mut blurred,
                &mut scratch,
                m,
                look.halo_sigma * m as f64,
            );
            std::mem::swap(&mut small, &mut blurred);
            let last = (m - 1) as f64;
            for y in 0..res as usize {
                let sy = ((y as f64 + 0.5) / 8.0 - 0.5).clamp(0.0, last);
                let y0 = sy.floor() as usize;
                let y1 = (y0 + 1).min(m - 1);
                let ty = sy - y0 as f64;
                for x in 0..res as usize {
                    let sx = ((x as f64 + 0.5) / 8.0 - 0.5).clamp(0.0, last);
                    let x0 = sx.floor() as usize;
                    let x1 = (x0 + 1).min(m - 1);
                    let tx = sx - x0 as f64;
                    let a = small[y0 * m + x0] * (1.0 - tx) + small[y0 * m + x1] * tx;
                    let b = small[y1 * m + x0] * (1.0 - tx) + small[y1 * m + x1] * tx;
                    lum[y * res as usize + x] += look.halo * (a * (1.0 - ty) + b * ty);
                }
            }
        }
        for l in lum.iter_mut() {
            *l = 1.0 - (-*l).exp();
        }
        lum
    };

    // Round-robin the variants so thermal drift hits them equally; min of reps.
    let variants = [
        replica::Variant::Full,
        replica::Variant::NoGraticule,
        replica::Variant::NoSample,
        replica::Variant::NoMask,
        replica::Variant::LinearEncode,
    ];
    let mut vtimes: Vec<Vec<f64>> = vec![Vec::new(); variants.len()];
    for _ in 0..reps {
        for (k, &var) in variants.iter().enumerate() {
            let t = Instant::now();
            let out = replica::composite(&look, &post_s4, chroma, var);
            vtimes[k].push(t.elapsed().as_secs_f64() * 1e3);
            std::hint::black_box(&out);
        }
    }
    let mins: Vec<f64> = vtimes.iter().map(|v| min_ms(v)).collect();
    let (f, ng, ns, nm, nl) = (mins[0], mins[1], mins[2], mins[3], mins[4]);
    println!("== S5 composite loop, differential cost ({res}², round-robin, min of {reps}) ==");
    println!("| piece removed | loop ms | cost of piece (loop − variant) | % of loop |");
    println!("|---|---:|---:|---:|");
    println!("| none (full loop) | {f:.1} | — | — |");
    for (name, v) in [
        ("graticule (graticule_lum per pixel)", ng),
        ("bilinear sample (warp gather)", ns),
        ("rounded-rect corner mask (hypot)", nm),
        ("sRGB encode (3× powf) → linear write", nl),
    ] {
        let d = f - v;
        println!("| {name} | {v:.1} | {d:+.1} | {:.1} % |", 100.0 * d / f);
    }
    let sum = (f - ng) + (f - ns) + (f - nm) + (f - nl);
    println!(
        "| remainder (per-pixel arithmetic + 3 byte stores) | — | {:.1} | {:.1} % |",
        f - sum,
        100.0 * (f - sum) / f
    );
    println!();

    // ---- primitives micro-benchmarks -------------------------------------------------------
    let n_ops = 1_000_000usize;
    let xs: Vec<f64> = (0..n_ops).map(|i| (i % 1000) as f64 / 1000.0).collect();
    let exp_ns = ns_per(n_ops, 3, || {
        let mut s = 0.0;
        for &x in &xs {
            s += (-x).exp();
        }
        s
    });
    let powf_ns = ns_per(n_ops, 3, || {
        let mut s = 0.0;
        for &x in &xs {
            s += x.powf(2.4);
        }
        s
    });
    let srgb_ns = ns_per(n_ops, 3, || {
        let mut s = 0.0;
        for &x in &xs {
            s += owb_sim::phosphor::srgb_encode(x);
        }
        s
    });
    let hypot_ns = ns_per(n_ops, 3, || {
        let mut s = 0.0;
        for &x in &xs {
            s += (x * 0.7).hypot(x * 0.3);
        }
        s
    });
    let floor_ns = ns_per(n_ops, 3, || {
        let mut s = 0.0;
        for &x in &xs {
            s += (x * 1023.0).floor();
        }
        s
    });
    // A separable blur of a 1024² f64 plane, σ = 0.0035·res (the bloom kernel).
    let plane = vec![0.001f64; 1024 * 1024];
    let mut dst = vec![0.0f64; 1024 * 1024];
    let mut tmp = vec![0.0f64; 1024 * 1024];
    let bloom_blur_ns = ns_per(1, 2, || {
        blur_into(&plane, &mut dst, &mut tmp, 1024, 0.0035 * 1024.0);
        dst[0]
    });
    // Memory bandwidth probe: sum 32 MB of f64.
    let big = vec![0.0001f64; 4 * 1024 * 1024];
    let bw_ns = ns_per(big.len(), 3, || {
        let mut s = 0.0;
        for &v in &big {
            s += v;
        }
        s
    });
    println!("== primitive costs (1 M ops, best of 3) ==");
    println!("| op | ns/op | 1 M ops |");
    println!("|---|---:|---:|");
    println!(
        "| `exp(−x)` (f64) | {:.1} | {:.1} ms |",
        exp_ns,
        exp_ns * n_ops as f64 / 1e6
    );
    println!(
        "| `x.powf(2.4)` (f64) | {:.1} | {:.1} ms |",
        powf_ns,
        powf_ns * n_ops as f64 / 1e6
    );
    println!(
        "| `srgb_encode(x)` (powf(1/2.4)) | {:.1} | {:.1} ms |",
        srgb_ns,
        srgb_ns * n_ops as f64 / 1e6
    );
    println!(
        "| `hypot` | {:.1} | {:.1} ms |",
        hypot_ns,
        hypot_ns * n_ops as f64 / 1e6
    );
    println!(
        "| `floor` | {:.1} | {:.1} ms |",
        floor_ns,
        floor_ns * n_ops as f64 / 1e6
    );
    println!(
        "| separable blur 1024² σ=3.58 px (bloom) | — | {:.1} ms |",
        bloom_blur_ns / 1e6
    );
    println!(
        "| read 32 MB f64 (bandwidth {:.1} GB/s) | {:.2} | — |",
        32.0 / (bw_ns / 1e9) / 1e9,
        bw_ns
    );
    println!();

    // ---- allocations -----------------------------------------------------------------------
    let (img, allocs, bytes) = count_allocs(|| look.render(&energy));
    assert_eq!(img.len(), 3 * (res * res) as usize);
    let mut sim = ScopeSim::with_look(&profile, look.clone());
    let frame = build_frame(res).0;
    let _ = sim.render_rgb(&frame); // warm (state lives in Beam; no realloc expected)
    let (_, allocs_rgb, bytes_rgb) = count_allocs(|| sim.render_rgb(&frame));
    let (_, allocs_png, bytes_png) = count_allocs(|| {
        let p = std::env::temp_dir().join("owb-crt-profile.png");
        owb_sim::render::save_png_rgb(&p, res, &img).expect("png");
        let _ = std::fs::remove_file(&p);
    });
    let (_, allocs_jpg, bytes_jpg) = count_allocs(|| jpeg_encode(res, &img, 85));
    println!("== allocations per call (counting global allocator) ==");
    println!("| call | allocs | bytes |");
    println!("|---|---:|---:|");
    println!("| `CrtLook::render` | {allocs} | {bytes} |");
    println!("| `ScopeSim::render_rgb` | {allocs_rgb} | {bytes_rgb} |");
    println!("| PNG save ({res}²) | {allocs_png} | {bytes_png} |");
    println!("| JPEG q85 | {allocs_jpg} | {bytes_jpg} |");
    println!();

    // ---- pipeline split --------------------------------------------------------------------
    let reps_pipe = reps.max(3);
    // analog chain alone: one warm ScopeSim, `chain.process` timed in place.
    let mut chain_sim = ScopeSim::with_look(&profile, look.clone());
    let mut chain_t = Vec::new();
    for _ in 0..reps_pipe {
        let t = Instant::now();
        let out = chain_sim.chain.process(&frame);
        chain_t.push(t.elapsed().as_secs_f64() * 1e3);
        std::hint::black_box(out.n);
    }
    // beam only: process_gated on a fresh beam each rep (no chain) — includes the first-touch
    // page faults of the ~40 MB of planes, so it is not the steady-state beam cost
    let beam_t = bench(reps_pipe, || {
        let mut s = ScopeSim::with_look(&profile, look.clone());
        let out = s.chain.process(&frame);
        let dt = frame.n as f64 / s.fs;
        let t = Instant::now();
        s.beam.process_gated(&out.xy, out.z.as_deref(), out.n, dt);
        let d = t.elapsed().as_secs_f64() * 1e3;
        std::hint::black_box(s.beam.energy()[0]);
        d
    });
    // beam only on a warm persistent sim: planes are already faulted in and reused, which is
    // what one frame of `owb view` / the GUI actually pays for the deposit + spot blur + decay
    let mut warm_beam_sim = ScopeSim::with_look(&profile, look.clone());
    let warm_out = warm_beam_sim.chain.process(&frame);
    let warm_dt = frame.n as f64 / warm_beam_sim.fs;
    for _ in 0..3 {
        warm_beam_sim
            .beam
            .process_gated(&warm_out.xy, warm_out.z.as_deref(), warm_out.n, warm_dt);
    }
    let beam_warm_t = bench(reps_pipe, || {
        let t = Instant::now();
        warm_beam_sim
            .beam
            .process_gated(&warm_out.xy, warm_out.z.as_deref(), warm_out.n, warm_dt);
        let d = t.elapsed().as_secs_f64() * 1e3;
        std::hint::black_box(warm_beam_sim.beam.energy()[0]);
        d
    });
    // `render_rgb` on a warm persistent sim: exactly what `owb view` does per frame.
    let mut warm_sim = ScopeSim::with_look(&profile, look.clone());
    for _ in 0..3 {
        std::hint::black_box(warm_sim.render_rgb(&frame));
    }
    let rgb_t = bench(reps_pipe, || warm_sim.render_rgb(&frame));
    let png_t = bench(reps_pipe, || {
        let p = std::env::temp_dir().join(format!("owb-crt-profile-{}.png", std::process::id()));
        owb_sim::render::save_png_rgb(&p, res, &img).expect("png");
        let n = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        let _ = std::fs::remove_file(&p);
        n
    });
    let jpg_t = bench(reps_pipe, || jpeg_encode(res, &img, 85));
    println!("== frame pipeline ({res}², mean of {reps_pipe}) ==");
    println!("| piece | ms |");
    println!("|---|---:|");
    println!(
        "| analog chain `process` (quantise, HP, skew, gain, bandwidth, noise) | {:.2} |",
        min_ms(&chain_t)
    );
    println!(
        "| beam `process_gated` (fresh sim, incl. first-touch page faults, 1 frame) | {:.1} |",
        mean_ms(&beam_t)
    );
    println!(
        "| beam `process_gated` (warm persistent sim, 1 frame) | {:.1} |",
        mean_ms(&beam_warm_t)
    );
    println!(
        "| `ScopeSim::render_rgb` end-to-end (warm sim, 1 frame) | {:.1} |",
        mean_ms(&rgb_t)
    );
    println!("| PNG encode ({res}² RGB) | {:.1} |", mean_ms(&png_t));
    println!("| JPEG q85 encode ({res}² RGB) | {:.1} |", mean_ms(&jpg_t));
    println!();

    // ---- scaling -----------------------------------------------------------------------------
    if !quick {
        println!("== resolution scaling (pre-optimisation replica, 2 reps each) ==");
        println!("| res | px | total ms | ms/Mpx | S1 | S2 bloom | S3 halo | S4 exp | S5 loop |");
        println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|");
        for rres in [256u32, 512, 1024, 2048] {
            let lk = CrtLook {
                res: rres,
                ..CrtLook::default()
            };
            let (e, _) = energy_plane(rres, 8);
            let mut tot = Vec::new();
            let mut acc = replica::Stages::default();
            for _ in 0..2 {
                let mut s = replica::Stages::default();
                let t = Instant::now();
                let out = replica::render_staged(&lk, &e, &mut s);
                tot.push(t.elapsed().as_secs_f64() * 1e3);
                std::hint::black_box(&out);
                acc.s1_lum_ms += s.s1_lum_ms;
                acc.s2_bloom_ms += s.s2_bloom_ms;
                acc.s3_halo_ms += s.s3_halo_ms;
                acc.s4_tonemap_ms += s.s4_tonemap_ms;
                acc.s5_loop_ms += s.s5_loop_ms;
            }
            let m = mean_ms(&tot);
            let px = (rres as f64) * (rres as f64);
            println!(
                "| {rres} | {:.3} M | {m:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} |",
                px / 1e6,
                m / (px / 1e6),
                acc.s1_lum_ms / 2.0,
                acc.s2_bloom_ms / 2.0,
                acc.s3_halo_ms / 2.0,
                acc.s4_tonemap_ms / 2.0,
                acc.s5_loop_ms / 2.0
            );
            let _ = std::hint::black_box(&e);
        }
        println!();
    }
}

/// The same separable blur as the replica/library (used for the primitive timing).
fn blur_into(src: &[f64], dst: &mut [f64], tmp: &mut [f64], res: usize, sigma_px: f64) {
    let sigma = sigma_px.max(1e-6);
    let radius = ((3.0 * sigma).ceil() as usize).clamp(1, res.max(1));
    let mut k = vec![0.0f64; 2 * radius + 1];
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
    let r = (k.len() / 2) as isize;
    let last = res as isize - 1;
    for y in 0..res {
        let row = y * res;
        for x in 0..res {
            let mut acc = 0.0;
            for (j, &w) in k.iter().enumerate() {
                let sx = (x as isize + j as isize - r).clamp(0, last) as usize;
                acc += src[row + sx] * w;
            }
            tmp[row + x] = acc;
        }
    }
    for y in 0..res {
        for x in 0..res {
            let mut acc = 0.0;
            for (j, &w) in k.iter().enumerate() {
                let sy = (y as isize + j as isize - r).clamp(0, last) as usize;
                acc += tmp[sy * res + x] * w;
            }
            dst[y * res + x] = acc;
        }
    }
}
