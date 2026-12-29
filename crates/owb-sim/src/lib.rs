//! owb-sim — VirtualScope: ScopeProfile, analog signal chain, beam/phosphor model, PNG render, self-calibration suite.
//!
//! The simulator is the display device and the acceptance oracle (docs/architecture.md §10).

pub mod analog;
pub mod beam;
pub mod calib;
pub mod crt;
mod detmath;
pub mod phosphor;
pub mod profile;
pub mod render;
pub mod selftest;

use owb_core::frame::Frame;

pub use analog::{AnalogChain, AnalogOut};
pub use beam::Beam;
pub use crt::{CrtLook, CrtScratch, CrtTables, Graticule};
pub use phosphor::Xy;
pub use profile::{Coupling, Reconstruction, ScopeProfile};

/// A test-only counting allocator (issue #56): it counts the blocks a single closure allocates
/// **on the calling thread**, so a frame's allocation count can be asserted exactly without a
/// process-global counter the other tests (which run in parallel on their own threads) could
/// perturb.
///
/// The counters are `const`-initialised, drop-free thread-locals: reading them inside `alloc`
/// can neither allocate nor register a TLS destructor, so the counter cannot recurse into
/// itself. Everything outside [`count`] passes straight through to the system allocator.
#[cfg(test)]
pub(crate) mod test_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static ON: Cell<bool> = const { Cell::new(false) };
        static BLOCKS: Cell<u64> = const { Cell::new(0) };
        static BYTES: Cell<u64> = const { Cell::new(0) };
    }

    struct Counting;

    impl Counting {
        #[inline]
        fn note(size: usize) {
            // `try_with`: during thread teardown a thread-local can be gone; counting is then
            // simply not on.
            if ON.try_with(Cell::get).unwrap_or(false) {
                BLOCKS.try_with(|c| c.set(c.get() + 1)).ok();
                BYTES.try_with(|c| c.set(c.get() + size as u64)).ok();
            }
        }
    }

    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            Self::note(layout.size());
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            Self::note(layout.size());
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            Self::note(new_size);
            unsafe { System.realloc(ptr, layout, new_size) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static GLOBAL: Counting = Counting;

    /// Blocks and bytes the calling thread allocates inside `f`.
    pub(crate) fn count<F: FnOnce()>(f: F) -> (u64, u64) {
        BLOCKS.with(|c| c.set(0));
        BYTES.with(|c| c.set(0));
        ON.with(|c| c.set(true));
        f();
        ON.with(|c| c.set(false));
        (BLOCKS.with(Cell::get), BYTES.with(Cell::get))
    }

    /// `available_parallelism()` as the two banded stages see it (capped at 8), for the block
    /// budgets below.
    pub(crate) fn band_workers() -> u64 {
        std::thread::available_parallelism()
            .map(|n| n.get() as u64)
            .unwrap_or(1)
            .min(8)
    }

    /// What one `thread::scope` with `workers - 1` empty spawned threads costs **right now**.
    ///
    /// A spawn is three blocks on an idle process and up to five when the test harness's other
    /// tests run in parallel (measured), which is why the budgets are measured here instead of
    /// hard-coded: the assertion is that a frame allocates *its one scope and nothing more*, not
    /// that `std`'s packet size is constant. `workers <= 1` is a serial pass: no scope at all.
    pub(crate) fn scope_cost(workers: u64) -> u64 {
        if workers <= 1 {
            return 0;
        }
        let (blocks, _) = count(|| {
            std::thread::scope(|scope| {
                for _ in 1..workers {
                    scope.spawn(|| {
                        std::hint::black_box(0u64);
                    });
                }
            });
        });
        blocks
    }
}

/// The complete virtual scope: analog chain feeding the beam/phosphor model.
pub struct ScopeSim {
    pub chain: AnalogChain,
    pub beam: Beam,
    pub res: u32,
    pub fs: f64,
    /// Photoreal CRT look. `None` = the plain grayscale oracle path (also the default of
    /// [`ScopeSim::new`]); `Some` = `render_rgb` uses it (and `render` keeps the oracle look).
    pub look: Option<CrtLook>,
    /// Per-pixel composite tables for `look`, rebuilt only when the look's geometry changes
    /// (see [`CrtTables::matches`]). Rendering many frames with one look builds them once.
    crt_tables: Option<std::sync::Arc<CrtTables>>,
    /// Reusable composite planes (luminance, bloom, halation) for `render_rgb_into`, sized once
    /// per resolution — see [`CrtScratch`]. The output buffer is the caller's.
    crt_scratch: CrtScratch,
}

impl ScopeSim {
    pub fn new(profile: &ScopeProfile) -> Self {
        let mut sim = Self::blank(profile.res);
        sim.reset_for(profile, None);
        sim
    }

    /// Build a scope whose beam/phosphor runs with the CRT look's phosphor parameters
    /// (spot σ, fast/slow decay, substeps); `render_rgb` composites through the look.
    pub fn with_look(profile: &ScopeProfile, look: CrtLook) -> Self {
        let mut sim = Self::blank(look.res);
        sim.reset_for(profile, Some(look));
        sim
    }

    /// An unconfigured scope at `res`: zeroed beam planes, a default chain, no look, no
    /// cached tables and no composite planes. [`ScopeSim::reset_for`] configures it, so
    /// construction and reuse share one code path (and the planes are allocated once, at
    /// the raster they will be used at).
    fn blank(res: u32) -> Self {
        Self {
            chain: AnalogChain::new(&ScopeProfile::ideal_dc()),
            beam: Beam::blank(res),
            res,
            fs: 1.0,
            look: None,
            crt_tables: None,
            crt_scratch: CrtScratch::new(),
        }
    }

    /// Rebuild this scope for `profile` (and `look`) **in place** — the state of
    /// [`ScopeSim::new`] (`look == None`) or [`ScopeSim::with_look`] (`look == Some`),
    /// ready for a replay from frame 0 — without reallocating the beam planes or the CRT
    /// composite scratch (issue #46).
    ///
    /// A graph edit changes the drawing, not the tube: the app rebuilds the scope, and
    /// the 9 MB of fresh `Beam` planes cost an allocation plus first-touch page faults
    /// inside the first replayed frame. This keeps them. Bit-for-bit identical to a fresh
    /// scope for the same arguments — the frame sequence after a reset equals a fresh
    /// `ScopeSim`'s (test `issue_46_reset_sim_matches_fresh_sim`), because every plane
    /// that carries state is zeroed and every coefficient is rebuilt exactly as `new` /
    /// `with_look` build it.
    ///
    /// The composite planes ([`CrtScratch`]) and the cached [`CrtTables`] are kept: the
    /// tables are re-validated per render by [`CrtTables::matches`], and every scratch
    /// plane is fully written before it is read, so neither can leak a stale byte into the
    /// image. A different raster resizes them once, on the first render after the reset.
    pub fn reset_for(&mut self, profile: &ScopeProfile, look: Option<CrtLook>) {
        match &look {
            // `with_look`: the tube's timing comes from the look (P31 fast decay plus the
            // slow tail), and the beam composes at unit exposure — the look's exposure is
            // applied in the composite.
            Some(l) => {
                self.beam.reset_for(
                    l.res,
                    l.phosphor_tau_ms / 1000.0,
                    l.substeps,
                    l.spot_sigma * l.res as f64,
                    1.0,
                );
                self.res = l.res;
            }
            // `new`: the profile's own phosphor parameters and exposure (oracle path).
            None => {
                self.beam.reset_for(
                    profile.res,
                    profile.phosphor_tau_ms / 1000.0,
                    profile.substeps,
                    profile.spot_sigma * profile.res as f64,
                    profile.exposure,
                );
                self.res = profile.res;
            }
        }
        // A ZOH chain hands the beam `zoh_os` sub-samples per input sample: each
        // sub-sample carries 1/zoh_os of the dwell so the frame's energy is invariant (#13).
        self.beam.set_oversampling(profile.os_factor());
        if let Some(l) = &look {
            if l.slow_frac > 0.0 {
                self.beam
                    .set_slow_decay(l.slow_frac, l.slow_tau_ms / 1000.0);
            }
        }
        self.chain.reset_for(profile);
        self.fs = profile.fs;
        self.look = look;
    }

    /// Process one frame and return the 8-bit gray image (res x res).
    pub fn render(&mut self, frame: &Frame) -> Vec<u8> {
        let mut img = Vec::new();
        self.render_into(frame, &mut img);
        img
    }

    /// Process one frame into a caller-owned grayscale buffer (resized to `res * res`), reusing
    /// it across frames. Byte-identical to [`ScopeSim::render`].
    pub fn render_into(&mut self, frame: &Frame, gray: &mut Vec<u8>) {
        let n = (self.res * self.res) as usize;
        gray.resize(n, 0);
        let out = self.chain.process(frame);
        let dt = frame.n as f64 / self.fs;
        // `z` blanking gates the deposit: a blanked transition draws nothing.
        self.beam
            .process_gated(&out.xy, out.z.as_deref(), out.n, dt);
        self.beam.tonemap_into(gray);
    }

    /// Process one frame and return the photoreal CRT image: RGB8, `3 * res * res` bytes,
    /// row-major, top row first. Uses `self.look` (or `CrtLook::default()` when `None`).
    ///
    /// The beam's f64 energy plane is folded into the look's **f32** luminance plane once per
    /// frame (see [`crt`]); only the look-constant per-pixel tables and the composite planes
    /// below outlive a frame. The returned `Vec` is the only per-frame allocation this path can
    /// avoid by API: frame loops that own their buffer call [`ScopeSim::render_rgb_into`].
    pub fn render_rgb(&mut self, frame: &Frame) -> Vec<u8> {
        let mut rgb = Vec::new();
        self.render_rgb_into(frame, &mut rgb);
        rgb
    }

    /// Process one frame into a caller-owned RGB8 buffer (`3 * res * res` bytes), reusing the
    /// buffer and the scope's composite planes ([`CrtScratch`]) across frames.
    ///
    /// Byte-identical to [`ScopeSim::render_rgb`]; once the resolution and look are unchanged a
    /// frame allocates nothing at all (the tables and the planes are already sized).
    pub fn render_rgb_into(&mut self, frame: &Frame, rgb: &mut Vec<u8>) {
        let out = self.chain.process(frame);
        let dt = frame.n as f64 / self.fs;
        self.beam
            .process_gated(&out.xy, out.z.as_deref(), out.n, dt);
        let look = self.look.clone().unwrap_or_else(|| CrtLook {
            res: self.res,
            ..CrtLook::default()
        });
        // Reuse the look's per-pixel tables (gather indices/weights, graticule, tube mask)
        // across frames; rebuild only when the look's geometry changed.
        let fresh = match &self.crt_tables {
            Some(t) => !t.matches(&look),
            None => true,
        };
        if fresh {
            self.crt_tables = Some(std::sync::Arc::new(CrtTables::build(&look)));
        }
        look.render_with_into(
            self.crt_tables.as_ref().expect("tables just built"),
            self.beam.energy(),
            rgb,
            &mut self.crt_scratch,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::frame::Frame;

    fn circle_frame(n: u32, fs: f64, f: f64, z: Option<Vec<f32>>) -> Frame {
        let mut xy = Vec::with_capacity(2 * n as usize);
        for i in 0..n as usize {
            let t = i as f64 / fs;
            let a = 2.0 * std::f64::consts::PI * f * t;
            xy.push(a.cos() as f32);
            xy.push(a.sin() as f32);
        }
        Frame {
            index: 0,
            n,
            xy,
            z,
            generation: 0,
        }
    }

    fn look_64() -> CrtLook {
        CrtLook {
            res: 64,
            graticule: None,
            ..CrtLook::default()
        }
    }

    fn sim_64() -> ScopeSim {
        let mut p = ScopeProfile::ideal_dc();
        p.res = 64;
        ScopeSim::with_look(&p, look_64())
    }

    #[test]
    fn rgb_render_shape_is_deterministic_and_green() {
        let f = circle_frame(400, 48_000.0, 1000.0, None);
        let mut a = sim_64();
        let img = a.render_rgb(&f);
        assert_eq!(img.len(), 3 * 64 * 64, "rgb buffer is 3*res*res");
        // Determinism: a fresh scope on the same frame is byte-identical.
        let mut b = sim_64();
        let img2 = b.render_rgb(&f);
        assert_eq!(img, img2, "render_rgb must be deterministic");
        // The trace is greenish: the brightest pixel has G > R and G > B.
        let mut best = 0usize;
        let mut best_lum = -1i32;
        for i in 0..(64 * 64) {
            let (r, g, b) = (
                img[3 * i] as i32,
                img[3 * i + 1] as i32,
                img[3 * i + 2] as i32,
            );
            let lum = r + g + b;
            if lum > best_lum {
                best_lum = lum;
                best = i;
            }
        }
        let (r, g, b) = (img[3 * best], img[3 * best + 1], img[3 * best + 2]);
        assert!(g > r && g > b, "trace pixel {r},{g},{b} must be P31 green");
    }

    #[test]
    fn rgb_render_uses_the_look_resolution() {
        let f = circle_frame(400, 48_000.0, 1000.0, None);
        let mut sim = sim_64();
        assert_eq!(sim.res, 64);
        let img = sim.render_rgb(&f);
        assert_eq!(img.len(), 3 * 64 * 64);
        // A look with glass 0 and no graticule renders a dark background before any frame.
        let dark = CrtLook {
            glass: 0.0,
            graticule: None,
            halo: 0.0,
            bloom: 0.0,
            ..look_64()
        };
        let zero = vec![0.0f64; 64 * 64];
        let img = dark.render(&zero);
        assert!(img.iter().all(|&v| v <= 2), "blank energy must be dark");
    }

    #[test]
    fn rgb_render_honours_z_blanking() {
        let f_on = circle_frame(400, 48_000.0, 1000.0, None);
        let f_off = circle_frame(400, 48_000.0, 1000.0, Some(vec![0.0; 400]));
        let mut sim = sim_64();
        let lit = sim.render_rgb(&f_on);
        assert!(lit.iter().any(|&v| v > 32), "ungated frame must be visible");
        let mut sim2 = sim_64();
        let blank = sim2.render_rgb(&f_off);
        let max = *blank.iter().max().unwrap();
        assert!(max <= 16, "z=0 frame must deposit nothing, max {max}");
        // The grayscale oracle honours the gate too.
        let mut g1 = sim_64();
        let gray_on = g1.render(&f_on);
        let mut g2 = sim_64();
        let gray_off = g2.render(&f_off);
        assert!(gray_on.iter().any(|&v| v > 32));
        assert!(
            gray_off.iter().all(|&v| v <= 2),
            "oracle must be dark when blanked"
        );
    }

    #[test]
    fn rgb_save_png_writes_a_valid_rgb_png() {
        let dir = std::env::temp_dir().join(format!("owb-rgb-png-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rgb.png");
        let rgb: Vec<u8> = (0..3 * 64 * 64).map(|i| (i % 251) as u8).collect();
        render::save_png_rgb(&path, 64, &rgb).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let dec = png::Decoder::new(std::io::BufReader::new(file));
        let reader = dec.read_info().unwrap();
        let info = reader.info();
        assert_eq!((info.width, info.height), (64, 64));
        assert_eq!(info.color_type, png::ColorType::Rgb);
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zoh_oversampling_keeps_the_frame_energy() {
        // Issue #13 at the ScopeSim level: the beam must know the chain's oversampling,
        // so a ZOH profile deposits the same total energy as the ideal one.
        let f = circle_frame(400, 48_000.0, 1000.0, None);
        let mut ideal = ScopeProfile::ideal_dc();
        ideal.res = 64;
        let mut zoh = ideal.clone();
        zoh.reconstruction = Reconstruction::Zoh;
        zoh.zoh_os = 8;

        let mut s1 = ScopeSim::new(&ideal);
        s1.render(&f);
        let mut s2 = ScopeSim::new(&zoh);
        s2.render(&f);

        assert_eq!(s1.beam.oversampling(), 1);
        assert_eq!(s2.beam.oversampling(), 8);
        let e1: f64 = s1.beam.energy().iter().sum();
        let e2: f64 = s2.beam.energy().iter().sum();
        assert!(e1 > 0.0);
        assert!(
            (e2 / e1 - 1.0).abs() < 0.02,
            "ZOH must not multiply the frame energy: ideal {e1} vs zoh {e2}"
        );
    }

    /// Issue #51: `render_rgb_into` reusing one buffer and the sim's scratch is byte-identical
    /// to `render_rgb` over consecutive frames, and the scratch is sized once (1) for the whole
    /// run. The oracle pair `render_into` / `render` is checked the same way.
    #[test]
    fn issue_51_render_rgb_into_matches_render_rgb() {
        let frames: Vec<Frame> = (0..3)
            .map(|i| circle_frame(400, 48_000.0, 800.0 + 300.0 * i as f64, None))
            .collect();

        // Two identical scopes: one returns a fresh Vec per frame, one writes into `buf`.
        let mut a = sim_64();
        let mut b = sim_64();
        assert_eq!(b.crt_scratch.grows(), 0, "a new sim allocates no plane");
        let mut buf = Vec::new();
        for (i, f) in frames.iter().enumerate() {
            let want = a.render_rgb(f);
            b.render_rgb_into(f, &mut buf);
            assert_eq!(buf.len(), 3 * 64 * 64);
            assert_eq!(buf, want, "frame {i}: render_rgb_into vs render_rgb");
            assert_eq!(
                b.crt_scratch.grows(),
                1,
                "frame {i} resized the sim's scratch (tables + planes are cached)"
            );
        }

        // The buffer itself: same pointer, same capacity on the next frame.
        let ptr = buf.as_ptr();
        let cap = buf.capacity();
        let again = a.render_rgb(&frames[0]);
        b.render_rgb_into(&frames[0], &mut buf);
        assert_eq!(again, buf, "the extra frame must still match");
        assert_eq!(buf.as_ptr(), ptr, "the out buffer must be reused");
        assert_eq!(buf.capacity(), cap, "…without growing");

        // The grayscale oracle: `render_into` reuses its caller buffer, byte-identical.
        let mut g1 = sim_64();
        let mut g2 = sim_64();
        let mut gray = Vec::new();
        for (i, f) in frames.iter().enumerate() {
            let want = g1.render(f);
            g2.render_into(f, &mut gray);
            assert_eq!(gray.len(), 64 * 64);
            assert_eq!(gray, want, "frame {i}: render_into vs render");
        }
    }

    /// Issue #46: rebuilding a scope in place is bit-for-bit a fresh scope. A used sim
    /// (every plane and every filter register carrying state from a different phase) is
    /// reset and then replayed; both the 8-bit images and the f64 energy planes must equal
    /// a `ScopeSim::with_look` built for the same profile/look, frame for frame — and the
    /// same for the oracle path through `ScopeSim::new`.
    #[test]
    fn issue_46_reset_sim_matches_fresh_sim() {
        let frames: Vec<Frame> = (0..3)
            .map(|i| circle_frame(400, 48_000.0, 800.0 + 300.0 * i as f64, None))
            .collect();
        let mut p = ScopeProfile::ideal_dc();
        p.res = 64;

        // A scope that has already rendered a *different* sequence: its beam planes, its
        // analog registers and its RNG are all mid-flight, not zero.
        let mut reused = sim_64();
        for (i, f) in frames.iter().enumerate() {
            let _ = reused.render_rgb(&frame_with_phase(f, i as f64));
        }
        reused.reset_for(&p, Some(look_64()));

        let mut fresh = sim_64();
        let (mut got, mut want) = (Vec::new(), Vec::new());
        for (i, f) in frames.iter().enumerate() {
            reused.render_rgb_into(f, &mut got);
            fresh.render_rgb_into(f, &mut want);
            assert_eq!(got, want, "frame {i}: image after reset vs fresh scope");
            // The energy plane is f64: equal here means the phosphor state is identical,
            // not merely equal after the 8-bit tone map.
            assert_eq!(
                reused.beam.energy(),
                fresh.beam.energy(),
                "frame {i}: energy plane after reset vs fresh scope"
            );
        }

        // The oracle path: `reset_for(.., None)` is `ScopeSim::new`.
        let mut oracle_used = ScopeSim::new(&p);
        for f in &frames {
            oracle_used.render(f);
        }
        oracle_used.reset_for(&p, None);
        let mut oracle_fresh = ScopeSim::new(&p);
        for (i, f) in frames.iter().enumerate() {
            assert_eq!(
                oracle_used.render(f),
                oracle_fresh.render(f),
                "oracle frame {i}: image after reset vs fresh scope"
            );
            assert_eq!(
                oracle_used.beam.energy(),
                oracle_fresh.beam.energy(),
                "oracle frame {i}: energy plane after reset vs fresh scope"
            );
        }
        assert!(
            oracle_used.look.is_none(),
            "the oracle reset keeps look = None"
        );

        // A reset can also take the scope to another raster (the CRT scratch resizes on
        // the next render); that still equals a fresh scope at the new raster.
        let mut small = CrtLook {
            res: 32,
            ..CrtLook::default()
        };
        small.graticule = None;
        let mut p32 = p.clone();
        p32.res = 32;
        reused.reset_for(&p32, Some(small.clone()));
        assert_eq!(reused.res, 32, "reset_for must adopt the look's raster");
        let mut fresh32 = ScopeSim::with_look(&p32, small);
        for (i, f) in frames.iter().enumerate() {
            reused.render_rgb_into(f, &mut got);
            fresh32.render_rgb_into(f, &mut want);
            assert_eq!(got, want, "frame {i}: 32² after a raster change");
        }
    }

    /// A copy of `f` with the samples phase-shifted, so a pre-reset render leaves the
    /// planes in a different state from the frames the test then replays.
    fn frame_with_phase(f: &Frame, phase: f64) -> Frame {
        let mut xy = f.xy.clone();
        let (a, b) = ((phase * 0.7).cos(), (phase * 0.7).sin());
        for i in 0..(xy.len() / 2) {
            let (x, y) = (f64::from(xy[2 * i]), f64::from(xy[2 * i + 1]));
            xy[2 * i] = (x * a - y * b) as f32;
            xy[2 * i + 1] = (x * b + y * a) as f32;
        }
        Frame {
            index: f.index + 1,
            n: f.n,
            xy,
            z: f.z.clone(),
            generation: f.generation,
        }
    }

    /// Issue #56 at the frame level: with the composite and the spot blur each running one
    /// `thread::scope` per frame, `ScopeSim::render_rgb_into` allocates the analog chain's
    /// output plus those two scopes' workers — nothing per band, per pass or per plane. The
    /// test-only counting allocator measures the calling thread, so the budget is exact.
    #[test]
    fn issue_56_render_rgb_frame_allocates_a_handful() {
        let frames: Vec<Frame> = (0..3)
            .map(|i| circle_frame(1600, 48_000.0, 800.0 + 100.0 * i as f64, None))
            .collect();
        let mut p = ScopeProfile::ideal_dc();
        p.res = 512;
        let mut sim = ScopeSim::with_look(
            &p,
            CrtLook {
                res: 512,
                ..CrtLook::default()
            },
        );
        let mut rgb = Vec::new();
        // Warm-up: planes, tables, kernels, barrier, output buffer.
        for f in &frames {
            sim.render_rgb_into(f, &mut rgb);
        }
        let grows = sim.crt_scratch.grows();
        let workers = crate::test_alloc::band_workers();
        // One chain output + the composite's scope + the spot blur's scope (both measured).
        let scope = crate::test_alloc::scope_cost(workers);
        let budget = 1 + 2 * scope;
        let (blocks, bytes) = crate::test_alloc::count(|| {
            sim.render_rgb_into(&frames[0], &mut rgb);
        });
        println!(
            "ScopeSim::render_rgb_into 512²: {blocks} blocks / {bytes} B per frame \
             ({workers} workers, budget {budget})"
        );
        assert_eq!(
            sim.crt_scratch.grows(),
            grows,
            "the frame resized the scratch"
        );
        assert!(
            blocks <= budget,
            "render_rgb_into allocated {blocks} blocks > {budget}: the banded passes are \
             spawning per pass again (114 blocks/frame at 512² before issue #56)"
        );
        // …and the reused buffer still holds a whole frame (byte-equality of the `*_into` and
        // returned forms is pinned by `issue_51_render_rgb_into_matches_render_rgb`; a frame is
        // not idempotent — it advances the phosphor — so it cannot be rendered twice here).
        assert_eq!(rgb.len(), 3 * 512 * 512);
    }
}
