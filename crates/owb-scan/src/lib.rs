//! owb-scan — Geo -> Frame: stroke ordering, budget allocation, arc-length resampling,
//! speed profile, transitions/blanking, prefilter, seam probe.
//!
//! CONTRACT (frozen signatures). Implement bodies + tests per tasks/<id>.md.

pub mod allocate;
pub mod filter;
pub mod order;
pub mod probe;
pub mod scan;
pub mod seam;

pub use scan::{scan_plan, scan_with_plan, ScanPlan, RETRACE_FACTOR};

use owb_core::frame::Frame;
use owb_core::geo::Geo;

/// How the frame budget is shared between strokes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Allocation {
    /// Proportional to arc length (constant speed = constant brightness; default).
    Length,
    /// Proportional to arc length x stroke weight (G-code feed: weight = 1/feed).
    TimeWeight,
    /// Equal samples per stroke.
    Uniform,
}

/// Stroke visit order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderMode {
    /// Solver: a cyclic tour over oriented strokes — nearest-neighbour, then 2-opt,
    /// Or-opt, 3-opt and ILS with candidate lists (issue #38). Reversal is allowed:
    /// an open stroke may be drawn from either end. Closed strokes stay forward.
    Solve,
    /// Keep the import order and the imported direction (trajectories: G-code already
    /// encodes the travel).
    Preserve,
}

/// What happens between strokes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blanking {
    /// Fast jump, beam on (a dim retrace).
    HardJump,
    /// Same jump, z = 0 on the transition samples (needs a Z channel).
    ZBlank,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScanParams {
    /// Samples per frame (the budget).
    pub n: u32,
    pub allocation: Allocation,
    pub order: OrderMode,
    /// Minimum samples spent on each transition between strokes (issue #38: a longer
    /// jump is given more samples so retraces are uniformly dim; this is the floor).
    pub blank_samples: u32,
    pub blanking: Blanking,
    /// Optional slew limiter: max |delta| per sample, normalised units.
    pub slew_limit: Option<f64>,
    /// Optional pre-filter cutoff in Hz (needs `fs`).
    pub prefilter_hz: Option<f64>,
    pub fs: f64,
}

impl ScanParams {
    pub fn new(n: u32, fs: f64) -> Self {
        Self {
            n,
            allocation: Allocation::Length,
            order: OrderMode::Solve,
            blank_samples: 2,
            blanking: Blanking::HardJump,
            slew_limit: None,
            prefilter_hz: None,
            fs,
        }
    }
}

/// One shape -> one closed frame of exactly `p.n` samples.
///
/// Builds the scan plan on every call. For many frames of one cue, use
/// [`scan_plan`] once + [`scan_with_plan`] per frame (issue #50).
pub fn scan_frame(geo: &Geo, p: &ScanParams, index: u64, generation: u32) -> Frame {
    scan::scan(geo, p, index, generation)
}
