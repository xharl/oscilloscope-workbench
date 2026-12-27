//! Beam and phosphor model (architecture §10.3, T-104).
//!
//! Every sample deposits constant energy (its dwell) spread uniformly along the
//! segment it draws. Brightness ∝ 1/speed therefore emerges by construction:
//! no per-stroke luminance heuristic exists.

use std::sync::{Arc, Barrier};

use crate::crt::{band_rows, PlanePtr};

pub struct Beam {
    pub res: u32,
    tau_s: f64,
    substeps: u32,
    spot_sigma_px: f64,
    exposure: f64,
    /// Fast component of the phosphor energy (already weighted by `1 - slow_frac`).
    acc: Vec<f64>,
    /// Slow (phosphorescence) component, weighted by `slow_frac`; zeros when off.
    slow: Vec<f64>,
    /// Combined image (`acc + slow`), what `energy()` hands out.
    total: Vec<f64>,
    /// Per-sub-step deposit of this frame, f64 like the original accumulator (so a σ = 0
    /// beam is bit-identical to the pre-optimisation code and the deposit keeps its full
    /// precision).
    delta: Vec<f64>,
    /// The same deposit quantised to f32 once per sub-step — the plane the spot blur
    /// actually runs on. Halving the tap width is what lets 64-lane chunks fit the load
    /// units; 1e-7 relative is far inside the 8-bit output's precision
    /// (see `f32_blur_matches_f64_reference_*`).
    dbuf: Vec<f32>,
    /// Ping-pong plane between the row and the column blur pass.
    scratch: Vec<f32>,
    slow_frac: f64,
    tau2_s: f64,
    /// Rate the incoming frame is sampled at, relative to the device rate (1 = device
    /// rate; `zoh_os` for a zero-order-hold chain). See [`Beam::set_oversampling`].
    os: u32,
    /// Normalised spot-blur kernel for `spot_sigma_px` (empty when σ is too small to matter),
    /// built once in f64 and widened to f32 for the blur; `krad` is its half-width in pixels.
    kernel: Vec<f32>,
    krad: i32,
    /// The two blur passes' band barrier, sized once per worker count and reused every frame
    /// (issue #56: one `thread::scope` per sub-step instead of one per pass).
    barrier: Option<Arc<Barrier>>,
    barrier_n: usize,
}

/// `available_parallelism()` capped at 8, resolved **once**.
///
/// The blur's band count is a property of the host, but a frame asks for it on every sub-step
/// and on Linux the query allocates a few blocks each time (~3 per call, issue #56). One
/// `LazyLock` read costs a load plus an acquire — the same memo `crt::WORKERS` uses.
static BLUR_WORKERS: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(MAX_BLUR_WORKERS)
});

/// Upper bound on the scoped worker threads the spot blur spawns (as `crt::MAX_WORKERS`): a band
/// is still 128 rows at 1024², far more work than the thread hand-off.
const MAX_BLUR_WORKERS: usize = 8;

/// Normalised 1-D Gaussian kernel of half-width `ceil(3σ)`; empty when that radius is 0.
fn spot_kernel(sigma: f64) -> Vec<f64> {
    if !(sigma > 0.0) {
        return Vec::new();
    }
    let radius = (3.0 * sigma).ceil() as i32;
    if radius < 1 {
        return Vec::new();
    }
    let mut k = vec![0.0f64; (2 * radius + 1) as usize];
    let mut sum = 0.0;
    for (i, kv) in k.iter_mut().enumerate() {
        let d = i as f64 - radius as f64;
        let v = (-0.5 * (d / sigma) * (d / sigma)).exp();
        *kv = v;
        sum += v;
    }
    for kv in k.iter_mut() {
        *kv /= sum;
    }
    k
}

impl Beam {
    pub fn new(res: u32, tau_s: f64, substeps: u32, spot_sigma_px: f64, exposure: f64) -> Self {
        let mut beam = Self::blank(res);
        beam.reset_for(res, tau_s, substeps, spot_sigma_px, exposure);
        beam
    }

    /// A beam with the six planes zeroed for `res` and no parameter configured yet:
    /// the allocation half of [`Beam::new`], which configures it through
    /// [`Beam::reset_for`]. One code path, so a reset can never drift from a fresh beam.
    pub(crate) fn blank(res: u32) -> Self {
        let n = (res as usize) * (res as usize);
        Self {
            res,
            tau_s: 1e-9,
            substeps: 1,
            spot_sigma_px: 0.0,
            exposure: 1.0,
            acc: vec![0.0; n],
            slow: vec![0.0; n],
            total: vec![0.0; n],
            delta: vec![0.0; n],
            dbuf: vec![0.0; n],
            scratch: vec![0.0; n],
            slow_frac: 0.0,
            tau2_s: 0.0,
            os: 1,
            kernel: Vec::new(),
            krad: 0,
            barrier: None,
            barrier_n: 0,
        }
    }

    /// Reconfigure this beam in place — the parameters of [`Beam::new`], with the
    /// phosphor state cleared — **without reallocating its planes** when `res` is
    /// unchanged (issue #46).
    ///
    /// `Beam::new` allocates 4 × 2 MiB + 1 MiB at 512² and every first touch of a fresh
    /// plane is a page fault inside the caller's first frame (the the reference Windows laptop measured the fresh
    /// beam at 2.4× the warm one: 4.4 vs 1.9 ms at 512²). A caller that rebuilds a scope
    /// for a graph edit — same tube, different drawing — can reset in place instead, and
    /// the result is bit-for-bit what `Beam::new` would have built:
    ///
    /// ```text
    /// let mut b = Beam::new(...);
    /// b.reset_for(...);            // == Beam::new(...) for the same arguments
    /// ```
    ///
    /// Which planes are cleared, and why that is enough:
    /// - `acc`, `slow`, `total` hold phosphor state across frames → zeroed, exactly the
    /// planes `Beam::new` fills with `0.0`.
    /// - `delta`, `dbuf`, `scratch` are scratch: `process_gated` fills `delta` at the head
    /// of every sub-step, and the two blur passes write every pixel of `scratch` and
    /// then of `dbuf` before anything reads them (both the serial and the banded paths
    /// cover all rows), so their contents can never reach the image.
    /// - The spot kernel is rebuilt only when σ actually changed (it is a few dozen
    /// floats); the band `Barrier` is kept as-is (it resets itself after each frame).
    ///
    /// `os` and the slow decay reset to `Beam::new`'s defaults (`1`, off): the caller that
    /// owns the profile applies [`Beam::set_oversampling`] / [`Beam::set_slow_decay`]
    /// after this, as [`ScopeSim::reset_for`](crate::ScopeSim::reset_for) does.
    pub fn reset_for(
        &mut self,
        res: u32,
        tau_s: f64,
        substeps: u32,
        spot_sigma_px: f64,
        exposure: f64,
    ) {
        let n = (res as usize) * (res as usize);
        if self.res != res {
            self.res = res;
            self.acc.resize(n, 0.0);
            self.slow.resize(n, 0.0);
            self.total.resize(n, 0.0);
            self.delta.resize(n, 0.0);
            self.dbuf.resize(n, 0.0);
            self.scratch.resize(n, 0.0);
        }
        // The state planes: `Beam::new` hands out zeros, so a reset must too.
        self.acc.fill(0.0);
        self.slow.fill(0.0);
        self.total.fill(0.0);
        self.tau_s = tau_s.max(1e-9);
        self.substeps = substeps.max(1);
        let sigma = spot_sigma_px.max(0.0);
        if sigma.to_bits() != self.spot_sigma_px.to_bits() {
            let fresh = spot_kernel(sigma);
            self.kernel.clear();
            self.kernel.extend(fresh.iter().map(|&v| v as f32));
            self.krad = (self.kernel.len() / 2) as i32;
        }
        self.spot_sigma_px = sigma;
        self.exposure = exposure;
        self.slow_frac = 0.0;
        self.tau2_s = 0.0;
        self.os = 1;
    }

    /// Declare that frames arrive at `os` times the device rate — the zero-order-hold
    /// case, where [`AnalogChain`](crate::AnalogChain) emits `zoh_os` held sub-samples
    /// per device sample (issue #13).
    ///
    /// A sample's deposit *is* its dwell, so a fed sub-sample carries `1/os` of a
    /// device sample's energy. Without this the same frame would deposit `os` times
    /// the energy and render `os` times brighter at `zoh_os = os`; with it the frame's
    /// total energy (and brightness) is independent of the reconstruction factor, and
    /// only the staircase droop changes. `1` is the default: frames fed at the device
    /// rate (`Reconstruction::Ideal`).
    pub fn set_oversampling(&mut self, os: u32) {
        self.os = os.max(1);
    }

    /// Oversampling factor frames are being fed at (see [`Beam::set_oversampling`]).
    pub fn oversampling(&self) -> u32 {
        self.os
    }

    /// Accumulated energy (the linear pre-tone-map image). For tests and probes.
    pub fn energy(&self) -> &[f64] {
        if self.slow_frac > 0.0 {
            &self.total
        } else {
            &self.acc
        }
    }

    pub fn clear(&mut self) {
        self.acc.fill(0.0);
        self.slow.fill(0.0);
        self.total.fill(0.0);
    }

    /// Process one frame: `xy` interleaved (2*n), `dt` = frame duration in seconds.
    /// The frame is a closed loop: sample `n-1` links back to sample 0.
    pub fn process(&mut self, xy: &[f64], n: usize, dt: f64) {
        self.process_gated(xy, None, n, dt);
    }

    /// Like [`Beam::process`], but each sample's deposited energy is scaled by its
    /// blanking weight `z[i]` in 0..1 (0 = beam cut off, the segment deposits nothing).
    pub fn process_gated(&mut self, xy: &[f64], z: Option<&[f64]>, n: usize, dt: f64) {
        // Issue #9: a caller may pass `n` samples' worth of promises with a shorter
        // buffer (empty or truncated). Degrade to the samples actually present
        // instead of indexing out of bounds (contracts rule 5).
        let n = n.min(xy.len() / 2);
        if n == 0 {
            return;
        }
        // A non-finite or negative duration is no elapsed time, not a poisoned decay.
        let dt = if dt.is_finite() && dt > 0.0 { dt } else { 0.0 };
        let k = self.substeps as usize;
        // Issue #12: sub-step `s` covers the samples of one `k`-th of the frame *and*
        // lasts one `k`-th of the frame's duration. Slicing the index range and the
        // time consistently (`dts = dt * slice_len / n`) keeps the frame's decay exact
        // for any `k`, including `k > n` (the empty slices deposit nothing and consume
        // no time) and `n` not divisible by `k` (the slice lengths sum to `n`).
        for s in 0..k {
            let start = s * n / k;
            let end = (s + 1) * n / k;
            if start >= end {
                continue;
            }
            self.delta.fill(0.0);
            self.deposit_range(xy, z, n, start, end);
            // The spot blur runs on the f32 plane; `blurred` picks which plane the decay
            // pass below reads.
            let blurred = self.spot_sigma_px > 0.0 && !self.kernel.is_empty();
            if blurred {
                self.blur_delta();
            }
            let dts = dt * (end - start) as f64 / n as f64;
            let decay1 = (-dts / self.tau_s).exp();
            let w2 = if self.slow_frac > 0.0 {
                self.slow_frac
            } else {
                0.0
            };
            let decay2 = if w2 > 0.0 {
                (-dts / self.tau2_s).exp()
            } else {
                0.0
            };
            let w1 = 1.0 - w2;
            let acc = &mut self.acc;
            let slow = &mut self.slow;
            let delta = &self.delta;
            let dbuf = &self.dbuf;
            // The deposit of this sub-step: the blurred f32 plane when σ > 0, the raw f64
            // plane otherwise (a constant condition, so the branch is hoisted/unswitched).
            let d = |i: usize| -> f64 {
                if blurred {
                    dbuf[i] as f64
                } else {
                    delta[i]
                }
            };
            if w2 > 0.0 {
                // One fused pass: decay both phosphor components and write the combined image
                // (`acc + slow`) in the same sweep instead of a second pass over three planes.
                let total = &mut self.total;
                for i in 0..acc.len() {
                    let di = d(i);
                    let a = acc[i] * decay1 + di * w1;
                    let s = slow[i] * decay2 + di * w2;
                    acc[i] = a;
                    slow[i] = s;
                    total[i] = a + s;
                }
            } else {
                for i in 0..acc.len() {
                    acc[i] = acc[i] * decay1 + d(i) * w1;
                }
            }
        }
    }

    /// Two-component phosphor decay: `frac` (0..1) of every deposit decays with the slow
    /// time constant `tau_s`; the rest keeps decaying with the beam's fast `tau`.
    pub fn set_slow_decay(&mut self, frac: f64, tau_s: f64) {
        self.slow_frac = if frac.is_finite() {
            frac.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.tau2_s = if tau_s.is_finite() && tau_s > 0.0 {
            tau_s
        } else {
            1e-9
        };
        self.slow.fill(0.0);
        self.total.fill(0.0);
    }

    /// Deposit samples [start, end) as segments: sample i draws to sample (i+1) % n.
    fn deposit_range(&mut self, xy: &[f64], z: Option<&[f64]>, n: usize, start: usize, end: usize) {
        // Issue #13: a fed sample's dwell is `1 / os` of a device sample's dwell, so the
        // frame's total deposit is the same at any oversampling factor.
        let dwell = 1.0 / self.os as f64;
        for i in start..end {
            let w = match z {
                Some(zs) => {
                    let v = zs.get(i).copied().unwrap_or(1.0);
                    if v.is_finite() {
                        v.clamp(0.0, 1.0)
                    } else {
                        1.0
                    }
                }
                None => 1.0,
            };
            if w <= 0.0 {
                continue;
            }
            let j = if i + 1 == n { 0 } else { i + 1 };
            let x0 = xy[2 * i];
            let y0 = xy[2 * i + 1];
            let x1 = xy[2 * j];
            let y1 = xy[2 * j + 1];
            self.deposit_segment(x0, y0, x1, y1, w * dwell);
        }
    }

    /// One sample's worth of energy (`w`, normally 1.0), spread uniformly along the segment.
    fn deposit_segment(&mut self, x0: f64, y0: f64, x1: f64, y1: f64, w: f64) {
        let scale = (self.res - 1) as f64;
        let px0 = (x0 * 0.5 + 0.5) * scale;
        let py0 = (y0 * 0.5 + 0.5) * scale;
        let px1 = (x1 * 0.5 + 0.5) * scale;
        let py1 = (y1 * 0.5 + 0.5) * scale;
        let dx = px1 - px0;
        let dy = py1 - py0;
        let len = (dx * dx + dy * dy).sqrt();
        let steps = ((len / 0.5).ceil() as usize).max(1);
        let e = w / steps as f64;
        for s in 0..steps {
            let t = (s as f64 + 0.5) / steps as f64;
            self.splat(px0 + t * dx, py0 + t * dy, e);
        }
    }

    #[inline]
    fn splat(&mut self, px: f64, py: f64, e: f64) {
        if !px.is_finite() || !py.is_finite() {
            return;
        }
        let ix = px.floor();
        let iy = py.floor();
        let fx = px - ix;
        let fy = py - iy;
        let ix = ix as i64;
        let iy = iy as i64;
        let r = self.res as i64;
        let w = [
            (ix, iy, (1.0 - fx) * (1.0 - fy)),
            (ix + 1, iy, fx * (1.0 - fy)),
            (ix, iy + 1, (1.0 - fx) * fy),
            (ix + 1, iy + 1, fx * fy),
        ];
        for (x, y, wt) in w {
            if x >= 0 && y >= 0 && x < r && y < r {
                self.delta[(y as usize) * (self.res as usize) + x as usize] += e * wt;
            }
        }
    }

    /// Separable Gaussian blur of the sub-step deposit (via `scratch`) with the cached spot
    /// kernel; row bands run in parallel (same per-pixel arithmetic as the serial loop).
    ///
    /// Input is the f64 deposit plane, output the f32 `dbuf`: the first (row) pass doubles as
    /// the single quantisation of this sub-step, so the blur itself moves 4 B/px per tap
    /// instead of 8.
    ///
    /// Both passes run inside **one** `thread::scope` (issue #56): the row bands are reused for
    /// the column pass, with the barrier between them, so a sub-step spawns `workers - 1`
    /// threads once instead of one scope per pass. The band split and the per-pixel arithmetic
    /// are unchanged — a row is produced by the same taps in the same order as before, and no
    /// pass reduces across bands, so the bytes do not depend on the band count at all
    /// (`f32_blur_matches_f64_reference_production_kernel` pins serial == 4 threads).
    fn blur_delta(&mut self) {
        if self.kernel.is_empty() {
            return;
        }
        let res = self.res as usize;
        // Up to 8 row bands (was 4): a band is still 128 rows at 1024², far more work than the
        // thread hand-off. Below 128² the pass costs less than the spawn, so stay serial.
        let workers = if res >= 128 {
            (*BLUR_WORKERS).min(res)
        } else {
            1
        };
        let r = self.krad as usize;
        if workers <= 1 {
            blur_pass(
                &self.delta,
                &mut self.scratch,
                res,
                &self.kernel,
                r,
                1,
                false,
            );
            blur_pass(&self.scratch, &mut self.dbuf, res, &self.kernel, r, 1, true);
            return;
        }
        let barrier = self.barrier(workers);
        let delta = PlanePtr::new(&mut self.delta);
        let scratch = PlanePtr::new(&mut self.scratch);
        let dbuf = PlanePtr::new(&mut self.dbuf);
        let kernel = self.kernel.as_slice();
        std::thread::scope(|scope| {
            for t in 1..workers {
                let bar = Arc::clone(&barrier);
                scope.spawn(move || {
                    blur_band_pair(delta, scratch, dbuf, res, kernel, r, t, workers, &bar);
                });
            }
            blur_band_pair(delta, scratch, dbuf, res, kernel, r, 0, workers, &barrier);
        });
    }

    /// The blur passes' band barrier for `n` participants, created on first use and reused after
    /// that (`Barrier` resets itself once every participant has arrived).
    fn barrier(&mut self, n: usize) -> Arc<Barrier> {
        let n = n.max(1);
        if self.barrier.is_none() || self.barrier_n != n {
            self.barrier = Some(Arc::new(Barrier::new(n)));
            self.barrier_n = n;
        }
        Arc::clone(self.barrier.as_ref().expect("barrier just built"))
    }

    /// Energy → 8-bit through the shared tone map `1 - exp(-v * exposure)`.
    ///
    /// The plane mapped is [`Beam::energy`] — `acc + slow` when the phosphor carries a slow
    /// tail, the fast component otherwise — not the fast accumulator alone (issue #75): the
    /// grayscale raster is the tube's image, and mapping `self.acc` silently dropped
    /// `slow_frac` of every deposit. The two are the same plane while `slow_frac == 0`, which is
    /// every caller today (`ScopeSim::new`, the oracle path, never calls `set_slow_decay`), so
    /// the change is byte-identical there.
    ///
    /// The value comes from `crate::crt::tonemap_in` — the same 65 536-step table the CRT
    /// composite uses (issue #48), so the grayscale oracle raster and the photoreal look share
    /// one shoulder. The table is interpolated, so its result differs from the direct `f64`
    /// exponential by at most 1e-7 in linear light: 2.6e-5 of one 8-bit step. A pixel whose
    /// `255 · t` sits within that of a rounding boundary therefore rounds one step differently;
    /// `tonemap_into_matches_the_direct_formula` bounds that to ≤ 1 LSB and pins the count.
    pub fn tonemap_into(&self, out: &mut [u8]) {
        let t = crate::crt::tonemap_lut();
        for (i, &v) in self.energy().iter().enumerate() {
            let s = f64::from(crate::crt::tonemap_in(t, v * self.exposure));
            out[i] = (s.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
}

/// A plane the blur can read: the f64 deposit (`delta`) or an f32 intermediate (`scratch`).
/// Taps are quantised to f32 on the way in, so the pass runs in f32 whatever the source.
trait BlurSrc: Copy + Sync {
    fn tap(self) -> f32;
}

impl BlurSrc for f32 {
    #[inline]
    fn tap(self) -> f32 {
        self
    }
}

impl BlurSrc for f64 {
    #[inline]
    fn tap(self) -> f32 {
        self as f32
    }
}

/// One pass of the spot blur: `src → dst` over rows (`!vertical`) or columns (`vertical`).
/// Taps outside the plane are skipped (zero padding), exactly like the original loop; the
/// output is split into row bands across `workers` threads.
///
/// The inner dot product is a single dependent chain (one add per tap, ~4 cycles each), so the
/// pass is latency-bound rather than bandwidth-bound: measured, f32 alone bought nothing
/// (13.1 → 13.0 ms at 1024², 4 threads). The interior therefore runs [`LANES`] neighbouring
/// output pixels at once — they share the weight of each tap, so one load per tap feeds a
/// vector of independent accumulators. Every pixel still sees the same taps in the same
/// ascending order with the same weights; only *independent* pixels share an instruction.
/// Borders keep the original clamped scalar loop.
const LANES: usize = 64;

fn blur_pass<S: BlurSrc>(
    src: &[S],
    dst: &mut [f32],
    res: usize,
    k: &[f32],
    r: usize,
    workers: usize,
    vertical: bool,
) {
    if workers <= 1 {
        blur_band(src, dst, res, k, r, vertical, 0);
        return;
    }
    let rows_per = res.div_ceil(workers);
    std::thread::scope(|scope| {
        for (bi, band) in dst.chunks_mut(rows_per * res).enumerate() {
            let y0 = bi * rows_per;
            scope.spawn(move || blur_band(src, band, res, k, r, vertical, y0));
        }
    });
}

/// Both spot-blur passes for one row band of a sub-step: `delta → scratch` (rows), a barrier,
/// then `scratch → dbuf` (columns).
///
/// The band takes the same rows out of both passes, which is what lets one scope serve both:
/// each pass reads its whole source plane (immutable for the length of that pass) and writes
/// only this band's rows of the destination — see `crt::PlanePtr` for the band discipline that
/// makes the raw-pointer accesses sound.
#[allow(clippy::too_many_arguments)]
fn blur_band_pair(
    delta: PlanePtr<f64>,
    scratch: PlanePtr<f32>,
    dbuf: PlanePtr<f32>,
    res: usize,
    k: &[f32],
    r: usize,
    t: usize,
    workers: usize,
    bar: &Barrier,
) {
    let (y0, y1) = band_rows(t, workers, res);
    if y0 < y1 {
        // SAFETY: reads all of `delta` (the deposit finished before the blur started and the
        // parent does not touch the plane during the scope) and writes this band's rows of
        // `scratch` only.
        let (src, dst) = unsafe { (delta.all(), scratch.rows_mut(y0, y1, res)) };
        blur_band(src, dst, res, k, r, false, y0);
    }
    bar.wait();
    if y0 < y1 {
        // SAFETY: reads all of `scratch` (every band's row pass is joined above) and writes this
        // band's rows of `dbuf` only.
        let (src, dst) = unsafe { (scratch.all(), dbuf.rows_mut(y0, y1, res)) };
        blur_band(src, dst, res, k, r, true, y0);
    }
}

/// One pass of the spot blur over the band that starts at row `y0`: `src → dst` over rows
/// (`!vertical`) or columns (`vertical`). Taps outside the plane are skipped (zero padding),
/// exactly like the original loop; `dst` holds only the band's rows.
fn blur_band<S: BlurSrc>(
    src: &[S],
    dst: &mut [f32],
    res: usize,
    k: &[f32],
    r: usize,
    vertical: bool,
    y0: usize,
) {
    for (local, row) in dst.chunks_mut(res).enumerate() {
        let y = y0 + local;
        if !vertical {
            let s = y * res;
            // Pixels [0, r) and [res - r, res) clamp a tap away; the interior does not.
            let lo_x = r.min(res);
            let hi_x = res.saturating_sub(r);
            for x in 0..lo_x {
                row[x] = tap_row(src, s, res, k, r, x);
            }
            // `saturating_sub`, like the neighbouring clamp: once the radius covers the
            // whole row (`--res 1`, issue #59) `lo_x > hi_x`, so the interior range is empty
            // rather than `0usize - 1`, which panics in a debug build.
            if hi_x.saturating_sub(lo_x) >= LANES {
                // Chunks of exactly LANES, the last one overlapping its predecessor:
                // rewriting a few pixels from the same taps costs nothing and keeps the
                // trip count constant, so the run is vectorised to the last pixel.
                let mut x = lo_x;
                while x < hi_x {
                    let xe = (x + LANES).min(hi_x);
                    let xs = xe - LANES;
                    let mut acc = [0.0f32; LANES];
                    for d in 0..=2 * r {
                        let kv = k[d];
                        let base = s + xs + d - r;
                        for (lane, a) in acc.iter_mut().enumerate() {
                            *a += src[base + lane].tap() * kv;
                        }
                    }
                    row[xs..xe].copy_from_slice(&acc);
                    x = xe;
                }
            } else {
                for x in lo_x..hi_x {
                    row[x] = tap_row(src, s, res, k, r, x);
                }
            }
            for x in hi_x..res {
                row[x] = tap_row(src, s, res, k, r, x);
            }
        } else {
            let lo = y.saturating_sub(r);
            let hi = (y + r).min(res - 1);
            if r <= y && y + r < res && res >= LANES {
                // Full window: every x is valid, so all of them can share loads.
                let mut x = 0;
                while x < res {
                    let xe = (x + LANES).min(res);
                    let xs = xe - LANES;
                    let mut acc = [0.0f32; LANES];
                    for d in 0..=2 * r {
                        let kv = k[d];
                        let base = (lo + d) * res + xs;
                        for (lane, a) in acc.iter_mut().enumerate() {
                            *a += src[base + lane].tap() * kv;
                        }
                    }
                    row[xs..xe].copy_from_slice(&acc);
                    x = xe;
                }
            } else {
                for x in 0..res {
                    let mut a = 0.0f32;
                    for sy in lo..=hi {
                        a += src[sy * res + x].tap() * k[sy + r - y];
                    }
                    row[x] = a;
                }
            }
        }
    }
}

/// One output pixel of the horizontal pass with the zero-padded tap window: the reference
/// arithmetic the interior lanes reproduce.
#[inline]
fn tap_row<S: BlurSrc>(src: &[S], s: usize, res: usize, k: &[f32], r: usize, x: usize) -> f32 {
    let lo = x.saturating_sub(r);
    let hi = (x + r).min(res - 1);
    let mut a = 0.0f32;
    for sx in lo..=hi {
        a += src[s + sx].tap() * k[sx + r - x];
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_frame(n: usize, x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<f64> {
        let mut xy = Vec::with_capacity(2 * n);
        for i in 0..n {
            let t = i as f64 / n as f64; // open polyline, last->first is the seam
            xy.push(x0 + (x1 - x0) * t);
            xy.push(y0 + (y1 - y0) * t);
        }
        xy
    }

    // ---- accuracy contract for the f32 spot blur ----

    /// Straightforward f64 separable blur of `plane` with the same zero-padded tap windows
    /// (`lo = x.saturating_sub(r)`, `hi = (x + r).min(res - 1)`, tap `sx + r - x`) and the same
    /// tap order: the pre-optimisation arithmetic, the reference the f32 pass must match.
    fn blur_reference_f64(plane: &[f64], res: usize, k: &[f64], r: usize) -> Vec<f64> {
        let mut rows = vec![0.0f64; plane.len()];
        for y in 0..res {
            let s = y * res;
            for x in 0..res {
                let lo = x.saturating_sub(r);
                let hi = (x + r).min(res - 1);
                let mut a = 0.0;
                for sx in lo..=hi {
                    a += plane[s + sx] * k[sx + r - x];
                }
                rows[s + x] = a;
            }
        }
        let mut out = vec![0.0f64; plane.len()];
        for y in 0..res {
            let lo = y.saturating_sub(r);
            let hi = (y + r).min(res - 1);
            for x in 0..res {
                let mut a = 0.0;
                for sy in lo..=hi {
                    a += rows[sy * res + x] * k[sy + r - y];
                }
                out[y * res + x] = a;
            }
        }
        out
    }

    /// The pre-optimisation scalar blur (one pass, clamped window, no lane chunks), kept as the
    /// bit-level reference for the interior fast path.
    fn blur_pass_scalar<S: BlurSrc>(
        src: &[S],
        dst: &mut [f32],
        res: usize,
        k: &[f32],
        r: usize,
        vertical: bool,
    ) {
        for y in 0..res {
            let row = &mut dst[y * res..(y + 1) * res];
            if !vertical {
                let s = y * res;
                for x in 0..res {
                    let lo = x.saturating_sub(r);
                    let hi = (x + r).min(res - 1);
                    let mut a = 0.0f32;
                    for sx in lo..=hi {
                        a += src[s + sx].tap() * k[sx + r - x];
                    }
                    row[x] = a;
                }
            } else {
                let lo = y.saturating_sub(r);
                let hi = (y + r).min(res - 1);
                for x in 0..res {
                    let mut a = 0.0f32;
                    for sy in lo..=hi {
                        a += src[sy * res + x].tap() * k[sy + r - y];
                    }
                    row[x] = a;
                }
            }
        }
    }

    /// Worst relative and absolute deviation of a blurred f32 plane from its f64 reference.
    fn deviation(got: &[f32], want: &[f64]) -> (f64, f64) {
        let mut worst_rel = 0.0f64;
        let mut max_abs = 0.0f64;
        for (i, &g) in got.iter().enumerate() {
            let w = want[i];
            let err = (g as f64 - w).abs();
            max_abs = max_abs.max(err);
            if w.abs() > 1e-12 {
                worst_rel = worst_rel.max(err / w.abs());
            }
        }
        (worst_rel, max_abs)
    }

    #[test]
    fn f32_blur_matches_f64_reference_single_pixel_5tap() {
        // One bright pixel through a 5×5 kernel (σ 0.5 px -> radius ceil(1.5) = 2).
        let res = 32usize;
        let sigma = 0.5f64;
        let mut b = Beam::new(res as u32, 0.1, 1, sigma, 1.0);
        assert_eq!(b.kernel.len(), 5, "σ 0.5 px must give a 5-tap kernel");
        assert_eq!(b.krad, 2);

        let (cx, cy) = (16usize, 16usize);
        let mut plane = vec![0.0f64; res * res];
        plane[cy * res + cx] = 1.0;

        let k64 = spot_kernel(sigma);
        let reference = blur_reference_f64(&plane, res, &k64, 2);
        b.delta.copy_from_slice(&plane);
        b.blur_delta();

        let (worst_rel, max_abs) = deviation(&b.dbuf, &reference);
        assert!(
            worst_rel < 1e-5,
            "f32 blur vs f64 reference: worst relative {worst_rel:e}, max |Δ| {max_abs:e}"
        );

        // The 5×5 window is actually reached and centred: symmetric about the bright pixel,
        // nothing outside the window.
        let at = |dx: isize, dy: isize| {
            b.dbuf[(cy as isize + dy) as usize * res + (cx as isize + dx) as usize]
        };
        let peak = at(0, 0);
        assert!(peak > 0.0, "the bright pixel must survive the blur");
        assert!((at(1, 0) - at(-1, 0)).abs() / peak < 1e-6, "row symmetry");
        assert!(
            (at(0, 2) - at(0, -2)).abs() / peak < 1e-6,
            "column symmetry"
        );
        assert!(
            at(3, 0) == 0.0 && at(0, 3) == 0.0,
            "outside the 5×5 window: zero"
        );

        // No energy is created or lost away from the border.
        let s32: f64 = b.dbuf.iter().map(|&v| v as f64).sum();
        let s64: f64 = reference.iter().sum();
        assert!(
            (s32 - s64).abs() / s64 < 1e-6,
            "blur must conserve energy: {s32} vs {s64}"
        );
    }

    #[test]
    fn f32_blur_matches_f64_reference_production_kernel() {
        // The real setup: σ = 0.0015 × res px (11 taps at 1024²), a delta plane with a bright
        // cluster on the diagonal *and* one in the corner (exercises both zero-padded windows).
        let res = 128usize;
        let sigma = 0.0015 * 1024.0; // 1.536 px -> radius 5, 11 taps
        let mut b = Beam::new(res as u32, 0.1, 1, sigma, 1.0);
        assert_eq!(b.kernel.len(), 11);
        let r = b.krad as usize;

        let mut plane = vec![0.0f64; res * res];
        for i in 0..res {
            plane[i * res + i] = f64::from(i as u16) * 0.01; // diagonal ramp
        }
        plane[0] = 3.0; // corner: half its taps fall outside the plane
        plane[res - 1] = 0.25;
        plane[(res - 1) * res] = 0.125;

        let k64 = spot_kernel(sigma);
        let reference = blur_reference_f64(&plane, res, &k64, r);
        b.delta.copy_from_slice(&plane);
        b.blur_delta();

        let (worst_rel, max_abs) = deviation(&b.dbuf, &reference);
        assert!(
            worst_rel < 1e-5,
            "f32 blur (11 taps, corner + diagonal) vs f64 reference: worst relative \
             {worst_rel:e}, max |Δ| {max_abs:e}"
        );

        // Independently of the thread count: row bands must not change a single pixel.
        let mut serial = vec![0.0f32; plane.len()];
        let mut parallel = vec![0.0f32; plane.len()];
        blur_pass(&plane, &mut serial, res, &b.kernel, r, 1, false);
        blur_pass(&plane, &mut parallel, res, &b.kernel, r, 4, false);
        assert_eq!(
            serial, parallel,
            "row bands must be bit-identical to serial"
        );
    }

    #[test]
    fn f32_blur_lane_chunks_match_the_scalar_loop() {
        // The `LANES`-wide interior (and its overlapping last chunk) must reproduce the
        // clamped scalar arithmetic bit for bit: same taps, same order, same weights.
        let res = 192usize; // interior 182: two full chunks of 64 plus an overlapping one
        let b = Beam::new(res as u32, 0.1, 1, 1.536, 1.0);
        assert_eq!(b.krad, 5);
        let r = b.krad as usize;
        let plane: Vec<f64> = (0..res * res)
            .map(|i| f64::from(((i * 37) % 101) as u16) * 0.01)
            .collect();

        let mut lanes = vec![0.0f32; plane.len()];
        let mut scalar = vec![0.0f32; plane.len()];
        blur_pass(&plane, &mut lanes, res, &b.kernel, r, 1, false);
        blur_pass_scalar(&plane, &mut scalar, res, &b.kernel, r, false);
        assert_eq!(lanes, scalar, "row lane chunks must equal the scalar loop");

        let mut lanes2 = vec![0.0f32; plane.len()];
        let mut scalar2 = vec![0.0f32; plane.len()];
        blur_pass(&lanes, &mut lanes2, res, &b.kernel, r, 1, true);
        blur_pass_scalar(&lanes, &mut scalar2, res, &b.kernel, r, true);
        assert_eq!(
            lanes2, scalar2,
            "column lane chunks must equal the scalar loop"
        );

        // A plane too narrow for a single chunk must fall back to the scalar loop exactly.
        let small = 64usize;
        let sb = Beam::new(small as u32, 0.1, 1, 1.536, 1.0);
        let sr = sb.krad as usize;
        let splane: Vec<f64> = (0..small * small).map(|i| (i % 7) as f64 * 0.1).collect();
        let mut l3 = vec![0.0f32; splane.len()];
        let mut s3 = vec![0.0f32; splane.len()];
        blur_pass(&splane, &mut l3, small, &sb.kernel, sr, 1, false);
        blur_pass_scalar(&splane, &mut s3, small, &sb.kernel, sr, false);
        assert_eq!(l3, s3, "narrow planes must fall back to the scalar loop");
    }

    // ---- issue #46: reset in place, no new planes ----

    /// A reset must keep every plane where it is (same pointer, same capacity, same
    /// length) and leave exactly the state `Beam::new` would have: the same frame
    /// sequence after the reset produces bit-identical f64 planes, even though the beam
    /// was mid-flight (nonzero phosphor, a warm barrier, a built kernel) before it.
    #[test]
    fn issue_46_beam_reset_reuses_allocation() {
        let res = 64u32;
        let (tau, substeps, sigma, exposure) = (0.030, 2u32, 1.536, 3.0);
        let frames: Vec<Vec<f64>> = (0..3)
            .map(|i| line_frame(200, -0.9, -0.5 + 0.4 * i as f64, 0.9, 0.5))
            .collect();

        let mut beam = Beam::new(res, tau, substeps, sigma, exposure);
        beam.set_slow_decay(0.2, 0.05);
        for xy in &frames {
            beam.process(xy, 200, 1.0 / 60.0);
        }
        assert!(
            beam.energy().iter().any(|&e| e > 0.0),
            "the pre-reset frames must actually deposit energy"
        );

        // Every plane: pointer, capacity and length before the reset.
        let planes = |b: &Beam| {
            [
                (b.acc.as_ptr() as usize, b.acc.capacity(), b.acc.len()),
                (b.slow.as_ptr() as usize, b.slow.capacity(), b.slow.len()),
                (b.total.as_ptr() as usize, b.total.capacity(), b.total.len()),
                (b.delta.as_ptr() as usize, b.delta.capacity(), b.delta.len()),
                (b.dbuf.as_ptr() as usize, b.dbuf.capacity(), b.dbuf.len()),
                (
                    b.scratch.as_ptr() as usize,
                    b.scratch.capacity(),
                    b.scratch.len(),
                ),
            ]
        };
        let before = planes(&beam);
        let kernel_ptr = beam.kernel.as_ptr() as usize;

        beam.reset_for(res, tau, substeps, sigma, exposure);
        beam.set_slow_decay(0.2, 0.05);
        assert_eq!(planes(&beam), before, "reset_for reallocated a plane");
        assert_eq!(
            beam.kernel.as_ptr() as usize,
            kernel_ptr,
            "an unchanged σ must not rebuild the kernel"
        );

        let mut fresh = Beam::new(res, tau, substeps, sigma, exposure);
        fresh.set_slow_decay(0.2, 0.05);
        for (i, xy) in frames.iter().enumerate() {
            beam.process(xy, 200, 1.0 / 60.0);
            fresh.process(xy, 200, 1.0 / 60.0);
            assert_eq!(
                beam.energy(),
                fresh.energy(),
                "frame {i}: energy after reset vs a fresh Beam::new"
            );
        }

        // A reset at another resolution must resize (and re-zero) the planes, and still
        // match a fresh beam there.
        let small = 32u32;
        beam.reset_for(small, tau, substeps, sigma, exposure);
        assert_eq!(beam.res, small);
        assert_eq!(beam.acc.len(), (small * small) as usize);
        let mut fresh_small = Beam::new(small, tau, substeps, sigma, exposure);
        for (i, xy) in frames.iter().enumerate() {
            beam.process(xy, 200, 1.0 / 60.0);
            fresh_small.process(xy, 200, 1.0 / 60.0);
            assert_eq!(
                beam.energy(),
                fresh_small.energy(),
                "frame {i} at {small}² after a raster change"
            );
        }
    }

    #[test]
    fn constant_speed_constant_brightness() {
        // Same n samples over a full-width line and a half-width line: the
        // energy per pixel must be 2x on the short line (brightness ∝ 1/speed).
        let res = 256u32;
        let n = 1000usize;
        let mut b = Beam::new(res, 100.0, 1, 0.0, 1.0);
        b.process(&line_frame(n, -0.9, 0.0, 0.9, 0.0), n, 1.0 / 60.0);
        let full: f64 = b.energy().iter().cloned().fold(0.0, f64::max);
        b.clear();
        b.process(&line_frame(n, -0.9, 0.0, 0.0, 0.0), n, 1.0 / 60.0);
        let half: f64 = b.energy().iter().cloned().fold(0.0, f64::max);
        let ratio = half / full;
        assert!((ratio - 2.0).abs() < 0.05, "ratio {ratio}");
    }

    #[test]
    fn energy_decays_with_tau() {
        let res = 64u32;
        let tau = 0.05;
        let mut b = Beam::new(res, tau, 1, 0.0, 1.0);
        let mut xy = vec![0.0; 2 * 4];
        for i in 0..4 {
            xy[2 * i] = 0.0;
            xy[2 * i + 1] = 0.0;
        }
        b.process(&xy, 4, 0.0); // deposit only (dt = 0 -> decay 1)
        let e0: f64 = b.energy().iter().sum();
        // now an off-screen frame: deposits nothing, only decay
        let off = vec![10.0; 2 * 4];
        b.process(&off, 4, tau * 2.0_f64.ln());
        let e1: f64 = b.energy().iter().sum();
        assert!((e1 / e0 - 0.5).abs() < 0.01, "decay {} vs 0.5", e1 / e0);
    }

    #[test]
    fn short_phosphor_needs_substeps() {
        let res = 32u32;
        let xy = line_frame(100, -0.9, 0.0, 0.9, 0.0);
        let mut one = Beam::new(res, 0.0005, 1, 0.0, 1.0);
        let mut many = Beam::new(res, 0.0005, 8, 0.0, 1.0);
        one.process(&xy, 100, 1.0 / 60.0);
        many.process(&xy, 100, 1.0 / 60.0);
        let s1: f64 = one.energy().iter().sum();
        let s2: f64 = many.energy().iter().sum();
        assert!(
            (s1 - s2).abs() / s1 > 0.05,
            "substeps must change a short-tau frame: {s1} vs {s2}"
        );
    }

    #[test]
    fn z_gate_scales_the_deposit() {
        // z = 0 everywhere -> the beam is blanked: no energy at all.
        let res = 32u32;
        let xy = line_frame(100, -0.9, 0.0, 0.9, 0.0);
        let mut b = Beam::new(res, 1.0, 1, 0.0, 1.0);
        let z0 = vec![0.0f64; 100];
        b.process_gated(&xy, Some(&z0), 100, 0.0);
        let e: f64 = b.energy().iter().sum();
        assert_eq!(e, 0.0, "a blanked frame must deposit nothing");
        // z = 0.5 everywhere -> half the energy of an ungated frame.
        let mut full = Beam::new(res, 1.0, 1, 0.0, 1.0);
        full.process(&xy, 100, 0.0);
        let zs = vec![0.5f64; 100];
        b.clear();
        b.process_gated(&xy, Some(&zs), 100, 0.0);
        let half: f64 = b.energy().iter().sum();
        let whole: f64 = full.energy().iter().sum();
        assert!((half / whole - 0.5).abs() < 1e-9, "ratio {}", half / whole);
    }

    // ---- issue #9: a truncated / empty xy buffer must degrade, never panic ----
    #[test]
    fn issue_9_beam_short_xy_is_guarded() {
        let mut b = Beam::new(8, 0.1, 1, 0.0, 1.0);
        // Empty buffer against a non-zero n (the filed panic, beam.rs:76).
        b.process(&[], 4, 0.016);
        assert!(b.energy().iter().all(|v| v.is_finite()));

        // Half the promised samples: only the pairs actually present are drawn.
        let mut b2 = Beam::new(8, 0.1, 1, 0.0, 1.0);
        b2.process(&[0.0, 0.0, 1.0, 1.0], 4, 0.016);
        let e: f64 = b2.energy().iter().sum();
        assert!(
            e.is_finite() && e > 0.0,
            "the present sample still deposits"
        );

        // An odd buffer drops the dangling half pair.
        let mut b3 = Beam::new(8, 0.1, 1, 0.0, 1.0);
        b3.process(&[0.0, 0.0, 1.0], 4, 0.016);
        assert!(b3.energy().iter().all(|v| v.is_finite()));

        // Sub-steps and gating must not resurrect the out-of-bounds index.
        let mut b4 = Beam::new(8, 0.1, 16, 0.0, 1.0);
        b4.process_gated(&[0.5, 0.5], Some(&[1.0, 1.0]), 4, 0.016);
        assert!(b4.energy().iter().all(|v| v.is_finite()));
    }

    // ---- issue #12: the frame's decay must be divided across substeps ----
    #[test]
    fn issue_12_substeps_gt_n_decays_the_whole_frame() {
        // No deposit on the second frame, dt = tau * ln 2 -> energy must halve,
        // however the frame is sliced into sub-steps.
        for &(k, n) in &[(1usize, 4usize), (8, 8), (64, 4), (3, 7), (5, 9)] {
            let tau = 0.05;
            let mut b = Beam::new(16, tau, k as u32, 0.0, 1.0);
            b.process(&vec![0.0; 2 * n], n, 0.0); // deposit only
            let e0: f64 = b.energy().iter().sum();
            assert!(e0 > 0.0);
            let off = vec![10.0f64; 2 * n]; // off-screen: deposits nothing
            b.process(&off, n, tau * 2.0_f64.ln());
            let e1: f64 = b.energy().iter().sum();
            assert!(
                (e1 / e0 - 0.5).abs() < 1e-6,
                "substeps {k}, n {n}: decay {} instead of 0.5",
                e1 / e0
            );
        }
    }

    // ---- issue #13: ZOH oversampling must not multiply the frame's energy ----
    #[test]
    fn issue_13_zoh_oversampling_preserves_frame_energy() {
        use crate::profile::Reconstruction;
        use crate::{ScopeProfile, ScopeSim};
        use owb_core::frame::Frame;

        let n = 800u32;
        let mut xy = Vec::with_capacity(2 * n as usize);
        for i in 0..n as usize {
            let t = i as f64 / n as f64 * std::f64::consts::TAU;
            xy.push((t.cos() * 0.8) as f32);
            xy.push((t.sin() * 0.8) as f32);
        }
        let frame = Frame::from_xy(0, n, xy);

        let base = {
            let mut p = ScopeProfile::ideal_dc();
            p.res = 64;
            p.fs = 96_000.0;
            p.phosphor_tau_ms = 0.0; // energy() is the deposit of this frame only
            p.exposure = 1.0;
            p
        };

        let mut ideal = ScopeSim::new(&base);
        ideal.render(&frame);
        let e_ideal: f64 = ideal.beam.energy().iter().sum();

        let mut zoh_p = base.clone();
        zoh_p.reconstruction = Reconstruction::Zoh;
        zoh_p.zoh_os = 8;
        let mut zoh = ScopeSim::new(&zoh_p);
        // The wiring `ScopeSim::new` owes the beam: the frame is fed at os x the
        // device rate, so every fed sample carries 1/os of a device sample's dwell.
        zoh.beam.set_oversampling(zoh.chain.os_factor());
        zoh.render(&frame);
        let e_zoh: f64 = zoh.beam.energy().iter().sum();

        assert!(e_ideal > 0.0);
        assert!(
            (e_zoh / e_ideal - 1.0).abs() < 1e-9,
            "ZOH at zoh_os=8 must deposit the same frame energy: {e_zoh} vs {e_ideal} \
             (ratio {})",
            e_zoh / e_ideal
        );
    }

    #[test]
    fn slow_tail_persists_and_decays() {
        // Put all the energy on a slow 50 ms tail: after a blank frame of
        // dt = 50 ms the energy must be down to e^-1 of the deposit.
        let res = 32u32;
        let xy = line_frame(64, -0.9, 0.0, 0.9, 0.0);
        let mut b = Beam::new(res, 0.00015, 1, 0.0, 1.0);
        b.set_slow_decay(1.0, 0.05);
        b.process(&xy, 64, 0.0);
        let e0: f64 = b.energy().iter().sum();
        assert!(e0 > 0.0);
        let off = vec![10.0f64; 2 * 64]; // off-screen: deposits nothing
        b.process_gated(&off, Some(&vec![0.0; 64]), 64, 0.05);
        let e1: f64 = b.energy().iter().sum();
        assert!(
            (e1 / e0 - (-1.0_f64).exp()).abs() < 0.01,
            "ratio {}",
            e1 / e0
        );
        // And the fast component alone (no slow decay) is gone after 50 ms at tau=0.15 ms.
        let mut fast = Beam::new(res, 0.00015, 1, 0.0, 1.0);
        fast.process(&xy, 64, 0.0);
        let f0: f64 = fast.energy().iter().sum();
        fast.process_gated(&off, Some(&vec![0.0; 64]), 64, 0.05);
        let f1: f64 = fast.energy().iter().sum();
        assert!(f1 / f0 < 1e-6, "fast tail must be gone: {}", f1 / f0);
    }

    // ---- issue #48: the shared LUT tone map on the oracle path ----

    /// `round(255 · clamp(1 − e^−L, 0, 1))` — the pre-#48 arithmetic, the reference the table
    /// has to reproduce.
    fn direct_byte(l: f64) -> u8 {
        ((1.0 - (-l).exp()).clamp(0.0, 1.0) * 255.0).round() as u8
    }

    /// The LUT path writes the same byte as the direct `f64` formula everywhere except within
    /// the table's error of a rounding boundary, and never more than one step away from it.
    #[test]
    fn tonemap_into_matches_the_direct_formula() {
        // 1024² = 1 M energies per exposure: a quadratic sweep of `L = v · exposure` over
        // [0, 40], so the first decades — where the curve is steepest and the 8-bit boundaries
        // sit closest together — get a very dense sample and the rest is still covered to 8e-5
        // in `L`.
        let res = 1024u32;
        let n = (res * res) as usize;
        for exposure in [1.0f64, 3.7, 0.25] {
            let mut b = Beam::new(res, 0.030, 1, 0.0, exposure);
            for (i, a) in b.acc.iter_mut().enumerate() {
                let u = i as f64 / (n - 1) as f64;
                *a = 40.0 * u * u / exposure;
            }
            let mut got = vec![0u8; n];
            b.tonemap_into(&mut got);
            let (mut max_d, mut n_diff) = (0i32, 0usize);
            for (i, &g) in got.iter().enumerate() {
                let want = direct_byte(b.acc[i] * exposure);
                let d = i32::from(g) - i32::from(want);
                if d != 0 {
                    n_diff += 1;
                    max_d = max_d.max(d.abs());
                }
            }
            assert!(
                max_d <= 1,
                "exposure {exposure}: {n_diff} bytes off by {max_d} LSB \
                 (the table's 1e-7 in linear light is 2.6e-5 of a step, so a flip is one step)"
            );
            // Sanity on the sweep itself: the bytes must span the whole range and stay monotone.
            assert_eq!(got[0], 0);
            assert_eq!(*got.last().unwrap(), 255);
            assert!(
                got.windows(2).all(|w| w[0] <= w[1]),
                "bytes must be monotone"
            );
            println!(
                "tonemap_into vs direct exp, exposure {exposure}: {n_diff} of {n} bytes differ, \
                 max |Δ| {max_d} LSB"
            );
        }
    }

    // ---- issue #75: the grayscale raster maps `energy()`, not the fast component ----

    /// Issue #75: `tonemap_into` mapped `self.acc`, the fast accumulator, while `energy()` hands
    /// out `acc + slow` when the phosphor carries a slow tail. No caller sets `slow_frac` today
    /// (the oracle path builds a look-less `ScopeSim`), so the bug was unreachable — and would
    /// have silently dropped `slow_frac` of every deposit from the grayscale raster for the first
    /// caller that turned the tail on.
    #[test]
    fn issue_75_grayscale_maps_the_slow_tail() {
        let res = 64u32;
        let n = (res * res) as usize;
        let mut b = Beam::new(res, 0.030, 1, 0.0, 1.0);
        // 6 % of every deposit on a 50 ms tail: `energy()` is then `acc + slow`, a plane the fast
        // accumulator alone is not.
        b.set_slow_decay(0.06, 0.05);
        let xy = line_frame(256, -0.85, -0.85, 0.85, 0.85);
        b.process(&xy, 256, 1.0 / 60.0);

        let mut got = vec![0u8; n];
        b.tonemap_into(&mut got);

        // The raster is the tone map of `energy()`: within the table's 1 LSB of the direct
        // formula, and lit wherever the tube holds energy.
        for i in 0..n {
            assert_eq!(
                b.energy()[i],
                b.acc[i] + b.slow[i],
                "pixel {i}: energy() must be the combined image while the slow tail is on"
            );
        }
        let mut max_d = 0i32;
        for (i, &g) in got.iter().enumerate() {
            let want = direct_byte(b.energy()[i] * b.exposure);
            max_d = max_d.max((i32::from(g) - i32::from(want)).abs());
        }
        assert!(
            max_d <= 1,
            "the grayscale raster is {max_d} LSB off the tone map of energy()"
        );

        // And it is not the fast-component raster: mapping `acc` (the pre-fix code) is a strictly
        // darker image wherever the tube is lit, so a monotone table must never reproduce these
        // bytes from `acc`.
        let lit: Vec<usize> = (0..n).filter(|&i| b.energy()[i] > 0.0).collect();
        assert!(
            lit.len() > 16,
            "the frame lit only {} pixels: nothing to compare",
            lit.len()
        );
        let differ = lit
            .iter()
            .filter(|&&i| got[i] != direct_byte(b.acc[i] * b.exposure))
            .count();
        for &i in &lit {
            assert!(
                got[i] >= direct_byte(b.acc[i] * b.exposure),
                "pixel {i}: the energy() raster is darker than the fast-component one"
            );
        }
        assert!(
            differ > 0,
            "every lit pixel matches the fast-component raster byte for byte — \
             `tonemap_into` is not mapping energy()"
        );
        println!(
            "issue #75: {differ} of {} lit pixels differ from the fast-component raster",
            lit.len()
        );
    }

    // ---- issue #59: `--res 1` must not underflow the blur's interior range ----

    /// `--res` is documented as `1..=4096`, but a 1-pixel raster panicked in a debug build:
    /// `blur_band` computed `hi_x - lo_x` with `lo_x = r.min(res)` and
    /// `hi_x = res.saturating_sub(r)`, so a kernel radius covering the whole row made
    /// `hi_x = 0 < lo_x = 1` and `0usize - 1` underflowed. Release builds wrapped and wrote a
    /// valid 1×1 PNG, which is why only debug dogfooding found it.
    #[test]
    fn issue_59_blur_survives_a_one_pixel_raster() {
        let sigma = 1.536; // 11 taps: r = 5, wider than every raster in this loop
        for res in 1..=8usize {
            let mut b = Beam::new(res as u32, 0.030, 1, sigma, 1.0);
            let r = b.krad as usize;
            assert!(
                r >= 1,
                "res {res}: the kernel must have a radius to reproduce #59"
            );

            let plane: Vec<f64> = (0..res * res)
                .map(|i| f64::from(((i * 29) % 71) as u16) * 0.01)
                .collect();
            let reference = blur_reference_f64(&plane, res, &spot_kernel(sigma), r);
            b.delta.copy_from_slice(&plane);
            b.blur_delta();

            let (worst_rel, max_abs) = deviation(&b.dbuf, &reference);
            assert!(
                worst_rel < 1e-5,
                "res {res}: blur vs the f64 reference, worst relative {worst_rel:e}, \
                 max |Δ| {max_abs:e}"
            );
            // Every pixel is written, finite, and the buffer keeps its size: a 1×1 raster is
            // one blurred pixel, not a panic.
            assert_eq!(b.dbuf.len(), res * res);
            assert!(b.dbuf.iter().all(|v| v.is_finite()), "res {res}");
        }

        // The CLI path end to end: a real deposit into a 1×1 raster.
        let mut b = Beam::new(1, 0.030, 1, sigma, 1.0);
        let xy = line_frame(32, -0.9, -0.9, 0.9, 0.9);
        b.process(&xy, 32, 1.0 / 60.0);
        assert_eq!(b.dbuf.len(), 1);
        assert!(
            b.energy()[0].is_finite() && b.energy()[0] > 0.0,
            "the 1×1 frame must carry the deposit, got {:?}",
            b.energy()
        );
    }
}
