//! Frame primitives: the transport unit (N samples at fs) and the clock geometry.

/// Clock geometry: `N = round(fs / fps)` samples per frame (exact, no drift).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameSpec {
    pub fs: f64,
    pub fps: f64,
}

impl FrameSpec {
    pub const fn new(fs: f64, fps: f64) -> Self {
        Self { fs, fps }
    }

    /// Samples per frame: `round(fs / fps)`.
    pub fn n(&self) -> u32 {
        (self.fs / self.fps).round() as u32
    }

    /// Frame period in seconds (`n / fs`).
    pub fn period_s(&self) -> f64 {
        self.n() as f64 / self.fs
    }
}

/// One immutable transport unit: `n` XY samples (+ optional Z) at the device rate.
///
/// A frame is a closed loop: sample `n-1` goes back to sample `0`, so the seam
/// (`seam_jump`) is a real path segment, not a jump.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub index: u64,
    pub n: u32,
    /// Interleaved X/Y: `[x0, y0, x1, y1, ...]`, length `2 * n`.
    pub xy: Vec<f32>,
    /// Optional intensity / blanking per sample, length `n`.
    pub z: Option<Vec<f32>>,
    /// Generation tag; the render plane crossfades when it changes.
    pub generation: u32,
}

impl Frame {
    pub fn new(index: u64, n: u32) -> Self {
        Self {
            index,
            n,
            xy: vec![0.0; 2 * n as usize],
            z: None,
            generation: 0,
        }
    }

    pub fn from_xy(index: u64, n: u32, xy: Vec<f32>) -> Self {
        assert_eq!(
            xy.len(),
            2 * n as usize,
            "xy must be interleaved with length 2*n"
        );
        Self {
            index,
            n,
            xy,
            z: None,
            generation: 0,
        }
    }

    #[inline]
    pub fn x(&self, i: usize) -> f32 {
        self.xy[2 * i]
    }

    #[inline]
    pub fn y(&self, i: usize) -> f32 {
        self.xy[2 * i + 1]
    }

    /// Euclidean distance between the last sample and the first (the frame seam).
    pub fn seam_jump(&self) -> f64 {
        if self.n == 0 {
            return 0.0;
        }
        let l = self.n as usize - 1;
        let dx = self.xy[0] as f64 - self.xy[2 * l] as f64;
        let dy = self.xy[1] as f64 - self.xy[2 * l + 1] as f64;
        (dx * dx + dy * dy).sqrt()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_spec_matches_budget_table() {
        // numbers.json -> N_per_frame
        assert_eq!(FrameSpec::new(96_000.0, 60.0).n(), 1600);
        assert_eq!(FrameSpec::new(48_000.0, 60.0).n(), 800);
        assert_eq!(FrameSpec::new(96_000.0, 120.0).n(), 800);
        assert_eq!(FrameSpec::new(44_100.0, 60.0).n(), 735);
        assert_eq!(FrameSpec::new(48_000.0, 30.0).n(), 1600);
        assert_eq!(FrameSpec::new(192_000.0, 60.0).n(), 3200);
    }

    #[test]
    fn frame_period_is_exact() {
        let s = FrameSpec::new(96_000.0, 60.0);
        assert!((s.period_s() - 1.0 / 60.0).abs() < 1e-12);
    }

    #[test]
    fn seam_jump_of_closed_circle_is_a_normal_step() {
        let n = 1600usize;
        let mut xy = Vec::with_capacity(2 * n);
        for i in 0..n {
            let a = 2.0 * std::f64::consts::PI * i as f64 / n as f64;
            xy.push(a.cos() as f32);
            xy.push(a.sin() as f32);
        }
        let f = Frame::from_xy(0, n as u32, xy);
        let step = ((f.x(1) - f.x(0)).powi(2) + (f.y(1) - f.y(0)).powi(2)).sqrt() as f64;
        assert!((f.seam_jump() - step).abs() < 1e-6);
    }
}
