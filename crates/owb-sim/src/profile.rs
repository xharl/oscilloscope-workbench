//! ScopeProfile — the parameter set of the virtual scope (architecture §10.2/§10.4).
//!
//! Every preset value that has a source in `tests/data/numbers.json` is annotated.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reconstruction {
    /// Ideal reconstruction: the digital stream is taken as-is (flat to Nyquist).
    Ideal,
    /// Zero-order hold: each sample is held for `zoh_os` sub-samples and the analog
    /// chain runs at `fs * zoh_os` — droop emerges from the staircase.
    Zoh,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Coupling {
    Dc,
    /// AC coupling. `corner_hz` is validated by the analog chain: only a finite
    /// `0 < corner_hz <= 0.45 * fs_eff` builds a high-pass; any other value (negative,
    /// zero, NaN, infinite) degrades to `Dc`, so the one-pole can never go unstable.
    HighPass {
        corner_hz: f64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScopeProfile {
    pub name: String,
    /// Device sample rate (Hz). The frame stream is at this rate.
    pub fs: f64,
    /// Optional quantization of the stream before reconstruction.
    pub quant_bits: Option<u8>,
    pub reconstruction: Reconstruction,
    /// Oversampling factor used only when `reconstruction == Zoh`.
    pub zoh_os: u32,
    pub coupling: Coupling,
    /// Y lag relative to X, in samples at `fs` (fractional allowed).
    pub skew_samples: f64,
    /// Y/X gain ratio (1.0 = matched).
    pub gain_ratio: f64,
    /// Deflection-amp low-pass per channel (Hz). 0.0 = transparent.
    /// Values >= 0.45 * fs_eff are also transparent: above the audio band is out of scope.
    pub amp_lp_x_hz: f64,
    pub amp_lp_y_hz: f64,
    /// RMS of added noise (uniform, zero mean). 0.0 = off.
    pub noise_rms: f64,
    /// Phosphor decay time constant (ms). P31 long glow ~ hundreds of ms → 100 ms default.
    pub phosphor_tau_ms: f64,
    /// Sub-steps per frame when tau is short (deposition/decay interleaved).
    pub substeps: u32,
    /// Beam spot sigma as a fraction of the screen (0.0015 = ~1.5 px at 1024).
    pub spot_sigma: f64,
    /// Tone-map exposure: `1 - exp(-v * exposure)` on the accumulated energy.
    pub exposure: f64,
    /// Simulator raster size (square).
    pub res: u32,
}

impl ScopeProfile {
    /// The all-defects-off reference: DC coupled, no filter, no quantizer, no noise.
    pub fn ideal_dc() -> Self {
        Self {
            name: "ideal-dc".into(),
            fs: 96_000.0,
            quant_bits: None,
            reconstruction: Reconstruction::Ideal,
            zoh_os: 8,
            coupling: Coupling::Dc,
            skew_samples: 0.0,
            gain_ratio: 1.0,
            amp_lp_x_hz: 0.0,
            amp_lp_y_hz: 0.0,
            noise_rms: 0.0,
            phosphor_tau_ms: 100.0,
            substeps: 1,
            spot_sigma: 0.0015,
            exposure: 6.0,
            res: 1024,
        }
    }

    /// Typical consumer sound-card output: AC coupled at the 15.9 Hz corner
    /// (numbers.json `ac_coupling["15.9"]`: 14.84 deg / -0.295 dB at 60 Hz) and a 20 kHz band.
    pub fn ac_soundcard_159() -> Self {
        Self {
            name: "ac-soundcard-15.9hz".into(),
            coupling: Coupling::HighPass { corner_hz: 15.9 },
            amp_lp_x_hz: 20_000.0,
            amp_lp_y_hz: 20_000.0,
            ..Self::ideal_dc()
        }
    }

    /// Tektronix 2205-like analog scope (note 01): X bandwidth 2 MHz, Y 20 MHz,
    /// X/Y phase +-3 deg to 50 kHz. Both bandwidths are above the audio band →
    /// transparent in the simulator (documented, not modelled as filters).
    pub fn tek_2205_like() -> Self {
        Self {
            name: "tek-2205-like".into(),
            amp_lp_x_hz: 2_000_000.0,
            amp_lp_y_hz: 20_000_000.0,
            ..Self::ideal_dc()
        }
    }

    /// Vector monitor class (note 01): XY deflection ~20 kHz small-signal.
    pub fn vectrex_like() -> Self {
        Self {
            name: "vectrex-like".into(),
            amp_lp_x_hz: 20_000.0,
            amp_lp_y_hz: 20_000.0,
            ..Self::ideal_dc()
        }
    }

    /// Digital storage oscilloscope in XY mode (implementation plan T-505): the
    /// acquisition-based display class of architecture §10.3 — a separate device
    /// class, not a CRT. What the model keeps is the acquisition defect that this
    /// class owns (8-bit quantisation) and the fact that it has no phosphor.
    pub fn dso_xy_like() -> Self {
        Self {
            name: "dso-xy-like".into(),
            // Same stream rate as `ideal-dc` (the M1 default). `owb sim` overwrites
            // `fs` with the WAV's rate, so this is only the in-crate value.
            // Engineering choice.
            fs: 96_000.0,
            // 8-bit acquisition ADC. numbers.json `quant["8"]`: lsb_frac 0.00390625
            // (= 0.39 % of full scale, i.e. 1/256 of a 2 Vpp span → 7.8125 mV at
            // 2 Vpp) and snr_db 49.93. In this profile's ±1 frame the same LSB is
            // 2/256 = 1/128, and `analog::quantize` snaps to exactly that grid.
            quant_bits: Some(8),
            // No ZOH: a DSO's XY display draws vectors between acquired samples;
            // the zero-order-hold staircase is an output-DAC defect of the sound-card
            // path, not of this display class (architecture §10.3). `zoh_os` is 1 so
            // a later switch to `Zoh` cannot silently oversample. Engineering choice.
            reconstruction: Reconstruction::Ideal,
            zoh_os: 1,
            // DSO XY inputs are DC coupled (task brief; calibration protocol #5 needs
            // a static line to hold with no sag, which only a DC path gives).
            coupling: Coupling::Dc,
            // Both channels are digitised by one timebase and sampled simultaneously,
            // so there is no inter-channel sample skew; the field's unit is samples
            // at `fs`, and 0 is the closest value it can express. Engineering choice.
            skew_samples: 0.0,
            // Matched V/div on both channels — the setup requirement of calibration
            // protocol #1, where any gain mismatch shows up as an axis-aligned
            // ellipse. Engineering choice.
            gain_ratio: 1.0,
            // 100 MHz-class analog front end. Engineering choice: numbers.json has no
            // DSO bandwidth figure. It is far above the audio band and above
            // 0.45 * fs, so `AnalogChain` builds no filter and the stage is
            // transparent, exactly as the field doc states; protocol #4 (step
            // response) is the test that would reveal a real front-end limit.
            amp_lp_x_hz: 100_000_000.0,
            amp_lp_y_hz: 100_000_000.0,
            // Off. The 8-bit quantiser already sits in the chain and numbers.json
            // `quant["8"].snr_db` = 49.93 dB is the quantisation-limited budget; an
            // extra independent noise term would double-count the device noise.
            // Engineering choice.
            noise_rms: 0.0,
            // Persistence off — a DSO has no phosphor, and the profile has no field
            // for "persistence" (task brief: use the closest documented value).
            // 0 ms is that value: `Beam::new` clamps τ to 1e-9 s, so the decay term
            // is exactly 0 and `acc = delta` — only the current frame is shown.
            phosphor_tau_ms: 0.0,
            // Must stay 1 while τ = 0: sub-stepping interleaves deposit and decay, so
            // k > 1 would decay each slice before the next lands and leave only the
            // last 1/k of the frame on screen. Engineering choice.
            substeps: 1,
            // ≈1 px σ at 1024 (FWHM ≈ 2.4 px): a DSO draws a vector trace, not a CRT
            // spot, and this is about as small as the bilinear deposit allows — the
            // splat already spreads a sample over ~0.5 px. Engineering choice.
            spot_sigma: 0.001,
            // Calibrated for this display class. With no phosphor build-up the image
            // is a single 1600-sample frame: a circle deposits 1600 energy units over
            // ~2890 px of trace (0.55/px) and the 1 px spot blur leaves a peak of
            // ~0.22 per pixel. Measured: exposure 2.5 → 110/255, 8 → 213/255. The CRT
            // default of 6 (tuned for a 100 ms τ and multi-frame accumulation)
            // computes to only ≈190/255 on one frame, i.e. a dull trace; 8 gives a
            // ≈205/255 core and still clips nothing across the rate range — the same
            // 1 kHz circle peaks at 148/255 @48k, 213/255 @96k and 252/255 @192k.
            // Brightness tracks samples per frame, which is inherent to "no
            // persistence" (constant energy per sample) and not a tuning artefact.
            // Engineering choice, measured at 60 fps — see tasks/results/dso-profile.md.
            exposure: 8.0,
            // Default M1 raster (architecture §10.2/§10.4). Engineering choice.
            res: 1024,
        }
    }

    pub fn presets() -> Vec<ScopeProfile> {
        vec![
            Self::ideal_dc(),
            Self::ac_soundcard_159(),
            Self::tek_2205_like(),
            Self::vectrex_like(),
            Self::dso_xy_like(),
        ]
    }

    pub fn by_name(name: &str) -> Option<ScopeProfile> {
        Self::presets().into_iter().find(|p| p.name == name)
    }

    /// Effective oversampling factor of the analog chain.
    pub fn os_factor(&self) -> u32 {
        match self.reconstruction {
            Reconstruction::Ideal => 1,
            Reconstruction::Zoh => self.zoh_os.max(1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::frame::Frame;

    #[test]
    fn presets_exist_and_look_up_by_name() {
        for p in ScopeProfile::presets() {
            let q = ScopeProfile::by_name(&p.name).expect("preset by name");
            assert_eq!(p, q);
        }
        assert!(ScopeProfile::by_name("nope").is_none());
    }

    #[test]
    fn default_is_dimensionless_and_quiet() {
        let p = ScopeProfile::ideal_dc();
        assert_eq!(p.coupling, Coupling::Dc);
        assert_eq!(p.reconstruction, Reconstruction::Ideal);
        assert_eq!(p.quant_bits, None);
        assert_eq!(p.skew_samples, 0.0);
        assert_eq!(p.gain_ratio, 1.0);
        assert_eq!(p.os_factor(), 1);
    }

    #[test]
    fn zoh_profile_oversamples() {
        let mut p = ScopeProfile::ideal_dc();
        p.reconstruction = Reconstruction::Zoh;
        p.zoh_os = 8;
        assert_eq!(p.os_factor(), 8);
    }

    #[test]
    fn dso_xy_preset_resolves_and_is_sane() {
        let p = ScopeProfile::dso_xy_like();
        assert_eq!(p.name, "dso-xy-like");
        // by_name finds it and round-trips every field (not just the name).
        let q = ScopeProfile::by_name("dso-xy-like").expect("dso-xy-like must resolve");
        assert_eq!(q.name, "dso-xy-like");
        assert_eq!(q, p);

        // The two defects that define the class.
        assert_eq!(q.quant_bits, Some(8), "8-bit acquisition");
        assert_eq!(q.coupling, Coupling::Dc, "DSO XY inputs are DC coupled");
        // No ZOH and no phosphor: this preset is one frame of 8-bit samples.
        assert_eq!(q.reconstruction, Reconstruction::Ideal);
        assert_eq!(q.os_factor(), 1, "no oversampling without ZOH");
        assert_eq!(q.phosphor_tau_ms, 0.0, "persistence off");
        assert_eq!(
            q.substeps, 1,
            "sub-steps would discard all but the last slice"
        );

        // Every numeric field finite and in a range the model can use.
        assert!(q.fs.is_finite() && q.fs > 0.0, "fs {}", q.fs);
        assert!(q.skew_samples.is_finite(), "skew {}", q.skew_samples);
        assert!(q.gain_ratio.is_finite() && q.gain_ratio > 0.0);
        // Front ends far above the audio band: transparent per the field doc
        // (`>= 0.45 * fs_eff` builds no filter).
        assert!(q.amp_lp_x_hz.is_finite() && q.amp_lp_x_hz >= 0.45 * q.fs);
        assert!(q.amp_lp_y_hz.is_finite() && q.amp_lp_y_hz >= 0.45 * q.fs);
        assert!(q.noise_rms.is_finite() && q.noise_rms >= 0.0);
        assert!(q.spot_sigma.is_finite() && q.spot_sigma > 0.0 && q.spot_sigma < 0.01);
        assert!(q.exposure.is_finite() && q.exposure > 0.0);
        assert!(q.phosphor_tau_ms.is_finite() && q.phosphor_tau_ms >= 0.0);
        assert!(q.res > 0 && q.substeps >= 1);

        // The four pre-existing presets keep their names, and this one is
        // registered exactly once (goldens and CLI defaults depend on the names).
        let presets = ScopeProfile::presets();
        let names: Vec<&str> = presets.iter().map(|p| p.name.as_str()).collect();
        for expected in [
            "ideal-dc",
            "ac-soundcard-15.9hz",
            "tek-2205-like",
            "vectrex-like",
            "dso-xy-like",
        ] {
            assert_eq!(
                names.iter().filter(|n| **n == expected).count(),
                1,
                "{expected} must be registered exactly once"
            );
        }
    }

    #[test]
    fn dso_xy_quantizes_to_8_bits() {
        // numbers.json `quant["8"]`: LSB = 1/256 of full scale; over this profile's
        // ±1 frame that is 2/256 = 1/128. Everything else in the chain is
        // transparent for this preset, so the output must land on that grid exactly,
        // and adjacent inputs less than an LSB apart must collapse to one code.
        let p = ScopeProfile::dso_xy_like();
        let lsb = 1.0 / 128.0;
        let mut chain = crate::AnalogChain::new(&p);

        let n = 8u32;
        let mut xy: Vec<f32> = Vec::new();
        for i in 0..n as usize {
            let v = 0.1 + 0.1 * i as f64;
            xy.push(v as f32);
            xy.push((-v) as f32);
        }
        let out = chain.process(&Frame::from_xy(0, n, xy));
        assert_eq!(out.n, n as usize);
        for (k, v) in out.xy.iter().enumerate() {
            let units = v / lsb;
            assert!(
                (units - units.round()).abs() < 1e-9,
                "sample {k} = {v} is off the 8-bit grid (step {lsb})"
            );
        }

        // Step size check: a quarter-LSB nudge must not move the code, a
        // three-quarter-LSB nudge must move it by exactly one.
        let code = |v: f64| {
            let mut c = crate::AnalogChain::new(&p);
            let out = c.process(&Frame::from_xy(0, 1, vec![v as f32, 0.0]));
            out.xy[0]
        };
        let base = code(0.5);
        assert!((base - 0.5).abs() < 1e-12, "0.5 is on the grid, got {base}");
        assert_eq!(code(0.5 + 0.25 * lsb), base, "quarter LSB must round back");
        assert!(
            (code(0.5 + 0.75 * lsb) - (base + lsb)).abs() < 1e-12,
            "three-quarter LSB must round up one step"
        );
    }

    #[test]
    fn dso_xy_has_no_persistence_between_frames() {
        // "Persistence off" means the second frame does not build on the first: two
        // identical frames must render byte-identically, and the trace must be
        // visible. A phosphor profile accumulates and fails this.
        let mut p = ScopeProfile::dso_xy_like();
        p.res = 64; // raster size is not what this test is about; keep it cheap
        let n = 160u32;
        let mut xy: Vec<f32> = Vec::new();
        for i in 0..n as usize {
            let t = i as f64 / n as f64 * std::f64::consts::TAU;
            xy.push((t.cos() * 0.8) as f32);
            xy.push((t.sin() * 0.8) as f32);
        }
        let frame = Frame::from_xy(0, n, xy);

        let mut dso = crate::ScopeSim::new(&p);
        let first = dso.render(&frame);
        let second = dso.render(&frame);
        assert!(
            first.iter().any(|&v| v > 0),
            "the 8-bit trace must still be visible"
        );
        assert_eq!(first, second, "frame 2 must not accumulate frame 1");

        // Contrast: the CRT default (τ = 100 ms) does accumulate and differs.
        let mut crt_profile = ScopeProfile::ideal_dc();
        crt_profile.res = 64;
        let mut crt = crate::ScopeSim::new(&crt_profile);
        let crt_first = crt.render(&frame);
        let crt_second = crt.render(&frame);
        assert_ne!(
            crt_first, crt_second,
            "a phosphor profile must accumulate; otherwise this test proves nothing"
        );
    }
}
