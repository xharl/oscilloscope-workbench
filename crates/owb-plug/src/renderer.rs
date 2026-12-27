//! `Renderer` — the host-free heart of the plugin: a compiled graph's frames, turned into
//! stereo audio (left = X, right = Y) driven by a transport position, never by a clock.
//!
//! # Why precompute
//!
//! `process()` runs on the audio thread, so it may not allocate, lock or log. Evaluating
//! `owb_graph::Plan::eval_frame` per audio block allocates (the scanner builds `Vec`s), so
//! the renderer does all graph work up front, in [`Renderer::new`], and `process()` only
//! reads a flat `f32` table.
//!
//! Two axes are precomputed:
//!
//! - **frame rate** — the plugin offers 30 and 60 fps, and the frame length is
//! `n = round(fs / fps)` samples (800 at 48 kHz / 60 fps). Both banks are built at
//! initialize time, so switching `FrameRate` never re-renders anything.
//! - **morph amount** — the `morph` node's `t` is the one parameter that changes the
//! geometry, so its range `[0, 1]` is sampled into [`MORPH_LEVELS`] frames per bank. A
//! runtime morph value reads the two neighbouring levels and blends them linearly.
//! Between two levels the blend is an approximation of `morph(t)` (the true morph is
//! evaluated at the 17 grid points, not at every `t`); that is the documented price of a
//! real-time-safe instrument and it is exact at the level grid.
//!
//! Everything else is per-sample arithmetic on the precomputed table: transport position
//! (beats -> samples at the host rate) picks the frame and the offset in it, and the frame
//! index picks the morph phase of the demo animation, so the picture — and thus the sound —
//! moves with the host transport.
//!
//! # Timeline
//!
//! The transport gives a position in beats; with `tempo` (quarter notes per minute) that is
//! `beat * 60 / tempo` seconds, and `* fs` is a sample position. From there:
//!
//! ```text
//! frame  = sample_position / n        (integer division, floor for negative positions)
//! offset = sample_position % n        (which sample of the frame is playing)
//! phase  = (frame mod cycle_frames) / cycle_frames
//! t      = morph * (0.5 - 0.5 cos(2*pi*phase))     // the animation, 4 s long
//! ```
//!
//! When the host is stopped (`playing == false`) the position freezes: the last sample
//! position is held and the scope keeps tracing the same closed loop, the way a scope does
//! when the sweep is parked. When there is no beat position at all but the host is playing,
//! the renderer continues from where it stopped rather than from zero.
//!
//! # Coordinates
//!
//! `owb-cli --example crt_preview` applies `to_screen` (negate Y) to the geometry before
//! scanning. The renderer applies the same reflection to the finished frame instead: every
//! scan stage (ordering, allocation, arc-length resampling) is invariant under a reflection,
//! so flipping after `scan` is exactly the same trajectory. The frame is clamped to the
//! scope's `[-1, 1]²` face, which is what a real CRT does with an overdriven signal.

use std::fmt;

use owb_graph::{FrameCtx, Graph, Node, Registry};

/// Morph levels precomputed per frame-rate bank (17 values sample `t` in `1/16` steps).
pub const MORPH_LEVELS: usize = 17;
/// Length of the demo morph animation, in seconds.
pub const CYCLE_SECONDS: f64 = 4.0;
/// Largest Y skew the `Skew` control can ask for, in samples.
pub const MAX_SKEW: usize = 16;
/// Frame rates the plugin offers, indexed by the `FrameRate` parameter value.
pub const FRAME_RATES: [f64; 2] = [30.0, 60.0];
/// Default scratch block size: plenty for any host until `initialize` reports the real
/// `max_buffer_size`.
pub const DEFAULT_MAX_BLOCK: usize = 8192;

// -------------------------------------------------------------------------- errors

/// Why a renderer could not be built, or a block could not be rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// `fs` is not a usable sample rate (non-finite, or fewer than 2 samples per frame).
    InvalidSampleRate,
    /// The graph did not compile (missing module, bad edge, cycle, ...).
    Graph(String),
    /// `eval_frame` failed.
    Eval(String),
    /// The scanner returned a frame of the wrong length for this bank.
    FrameShape {
        level: usize,
        expected: u32,
        got: u32,
    },
    /// `render_block` was asked for more samples than the scratch buffer holds; the caller
    /// must [`Renderer::reserve`] that many samples first (the plugin does so in
    /// `initialize`).
    BlockTooLarge { requested: usize, capacity: usize },
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RenderError::InvalidSampleRate => f.write_str("invalid sample rate"),
            RenderError::Graph(e) => write!(f, "graph: {e}"),
            RenderError::Eval(e) => write!(f, "eval: {e}"),
            RenderError::FrameShape {
                level,
                expected,
                got,
            } => write!(f, "level {level}: expected {expected} samples, got {got}"),
            RenderError::BlockTooLarge {
                requested,
                capacity,
            } => write!(
                f,
                "block of {requested} samples exceeds capacity {capacity}"
            ),
        }
    }
}

impl std::error::Error for RenderError {}

// ----------------------------------------------------------------------- transport

/// What the renderer is allowed to know about the host transport. A plain value: no
/// dependency on the plugin framework, so the tests drive it directly.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransportState {
    /// Whether the host transport is rolling.
    pub playing: bool,
    /// Tempo in beats per minute. Non-finite or non-positive values fall back to 120.
    pub tempo: f64,
    /// Position in quarter notes at the start of the block, when the host reports one.
    pub beat: Option<f64>,
}

impl TransportState {
    /// A stopped transport at the origin with a 120 BPM fallback tempo.
    pub const fn stopped() -> Self {
        Self {
            playing: false,
            tempo: 120.0,
            beat: None,
        }
    }

    /// A rolling transport at `beat` with a 120 BPM fallback tempo.
    pub const fn playing_at(beat: f64) -> Self {
        Self {
            playing: true,
            tempo: 120.0,
            beat: Some(beat),
        }
    }
}

// ------------------------------------------------------------------------ controls

/// The frame rate selected by the `FrameRate` parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameRate {
    Fps30,
    Fps60,
}

impl FrameRate {
    /// Index into [`FRAME_RATES`] and into the renderer's bank array.
    pub const fn index(self) -> usize {
        match self {
            FrameRate::Fps30 => 0,
            FrameRate::Fps60 => 1,
        }
    }

    /// The nominal rate in frames per second.
    pub const fn fps(self) -> f64 {
        FRAME_RATES[self.index()]
    }

    /// Map a parameter value (`0` = 30 fps, anything else = 60 fps).
    pub const fn from_param(value: i32) -> Self {
        if value == 0 {
            FrameRate::Fps30
        } else {
            FrameRate::Fps60
        }
    }
}

/// One block's worth of control values, copied from the plugin parameters before the
/// render loop. Invalid values are neutralised here, not in `process`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Controls {
    pub frame_rate: FrameRate,
    /// Output gain (`Exposure`), clamped to `[0, 1]`.
    pub exposure: f64,
    /// Morph amount, clamped to `[0, 1]`; scales the animation's morph phase.
    pub morph: f64,
    /// Y-vs-X delay in samples (`Skew`, the smallest audio-rate slice of
    /// `ScopeProfile::skew_samples`), clamped to [`MAX_SKEW`].
    pub skew: usize,
}

impl Default for Controls {
    fn default() -> Self {
        Self {
            frame_rate: FrameRate::Fps60,
            exposure: 0.8,
            morph: 1.0,
            skew: 0,
        }
    }
}

// --------------------------------------------------------------------------- bank

/// One frame rate's precomputed frames: [`MORPH_LEVELS`] closed loops of `2 * n` interleaved
/// X/Y samples, already flipped to screen coordinates and clamped to `[-1, 1]`.
struct Bank {
    /// Samples per frame at the host rate.
    n: usize,
    /// Frames per animation cycle (`round(fps * CYCLE_SECONDS)`).
    cycle_frames: i64,
    /// `MORPH_LEVELS * 2 * n` samples, level-major.
    samples: Vec<f32>,
}

impl Bank {
    fn stride(&self) -> usize {
        2 * self.n
    }
}

// ----------------------------------------------------------------------- renderer

/// Precomputed frames plus the cursor state needed to turn transport position into samples.
///
/// `Renderer` is the whole audio path of the plugin: it owns every buffer the audio thread
/// touches, and [`Renderer::render_block`] does no I/O, allocation, locking or logging.
pub struct Renderer {
    fs: f64,
    /// Banks indexed by [`FrameRate::index`]; `None` only if that rate could not be built.
    banks: [Option<Bank>; 2],
    /// Interleaved stereo output, reused by every block.
    scratch: Vec<f32>,
    /// Last sample position reached (the freeze point when the host stops).
    last_sample: i64,
    /// The `Skew` delay line for Y. One extra slot: writing the current sample must not
    /// destroy the value `MAX_SKEW` samples old.
    delay: [f32; MAX_SKEW + 1],
    /// Write cursor into `delay`.
    delay_pos: usize,
}

impl Renderer {
    /// Compile `graph` and precompute both frame-rate banks at `fs`.
    pub fn new(graph: &Graph, fs: f64) -> Result<Self, RenderError> {
        if !fs.is_finite() || fs <= 0.0 {
            return Err(RenderError::InvalidSampleRate);
        }
        let morph = graph
            .nodes
            .iter()
            .find(|node| node.kind == "morph")
            .map(|node| MorphTarget {
                id: node.id.clone(),
                mode: node
                    .params
                    .get(1)
                    .copied()
                    .filter(|mode| mode.is_finite())
                    .unwrap_or(1.0),
            });
        let mut banks: [Option<Bank>; 2] = [None, None];
        for (slot, rate) in banks.iter_mut().zip([FrameRate::Fps30, FrameRate::Fps60]) {
            *slot = Some(build_bank(graph, rate, fs, morph.as_ref())?);
        }
        Ok(Self {
            fs,
            banks,
            scratch: vec![0.0; 2 * DEFAULT_MAX_BLOCK],
            last_sample: 0,
            delay: [0.0; MAX_SKEW + 1],
            delay_pos: 0,
        })
    }

    /// The plugin's out-of-the-box source: Hershey "HI" -> fit -> morph -> scan.
    pub fn demo(fs: f64) -> Result<Self, RenderError> {
        Self::new(&demo_graph(), fs)
    }

    /// Host sample rate this renderer was built for.
    pub fn sample_rate(&self) -> f64 {
        self.fs
    }

    /// Samples per frame for `rate`, or `None` when that bank is unavailable.
    pub fn frame_samples(&self, rate: FrameRate) -> Option<usize> {
        self.banks[rate.index()].as_ref().map(|bank| bank.n)
    }

    /// Make room for blocks of up to `max_block` samples. Allocation, so call it from
    /// `initialize` — never from `process`.
    pub fn reserve(&mut self, max_block: usize) {
        let need = 2 * max_block.max(1);
        if self.scratch.len() < need {
            self.scratch.resize(need, 0.0);
        }
    }

    /// Clear the cursor, the freeze point and the skew delay line. No allocation.
    pub fn reset(&mut self) {
        self.last_sample = 0;
        self.delay = [0.0; MAX_SKEW + 1];
        self.delay_pos = 0;
    }

    /// Render `n` stereo frames into the internal scratch buffer and return the interleaved
    /// `[x0, y0, x1, y1, ...]` slice (`2 * n` samples).
    ///
    /// Allocation-free, lock-free, deterministic: for a fixed transport and a fixed set of
    /// controls the output is bit-identical every call.
    pub fn render_block(
        &mut self,
        transport: TransportState,
        controls: Controls,
        n: usize,
    ) -> Result<&[f32], RenderError> {
        if 2 * n > self.scratch.len() {
            return Err(RenderError::BlockTooLarge {
                requested: 2 * n,
                capacity: self.scratch.len(),
            });
        }
        if n == 0 {
            return Ok(&self.scratch[..0]);
        }

        // Split the borrows so the bank (read) and the scratch (write) can be held at once.
        let Self {
            fs,
            banks,
            scratch,
            last_sample,
            delay,
            delay_pos,
        } = self;

        let bank = banks[controls.frame_rate.index()]
            .as_ref()
            .ok_or(RenderError::InvalidSampleRate)?;
        let n_frame = bank.n as i64;
        let stride = bank.stride();
        let cycle = bank.cycle_frames.max(1);

        let tempo = if transport.tempo.is_finite() && transport.tempo > 0.0 {
            transport.tempo
        } else {
            120.0
        };
        let start = if transport.playing {
            match transport.beat {
                Some(beat) if beat.is_finite() => {
                    // Clamp so `start + i` can never overflow, however absurd the position.
                    (beat * 60.0 / tempo * *fs)
                        .round()
                        .clamp(-((1_i64 << 62) as f64), (1_i64 << 62) as f64)
                        as i64
                }
                // No musical position: continue where we left off.
                _ => *last_sample,
            }
        } else {
            // Stopped: freeze on the last position, like a parked sweep.
            *last_sample
        };

        let exposure = if controls.exposure.is_finite() {
            controls.exposure.clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let morph = if controls.morph.is_finite() {
            controls.morph.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let skew = controls.skew.min(MAX_SKEW);

        let out = &mut scratch[..2 * n];
        let level_span = (MORPH_LEVELS - 1) as f64;
        let mut cached_frame = i64::MIN;
        let mut cached_t = 0.0f64;

        for (i, pair) in out.chunks_exact_mut(2).enumerate() {
            let pos = start + i as i64;
            let frame = pos.div_euclid(n_frame);
            let offset = pos.rem_euclid(n_frame) as usize;

            if frame != cached_frame {
                let phase = frame.rem_euclid(cycle) as f64 / cycle as f64;
                let anim = 0.5 - 0.5 * (std::f64::consts::TAU * phase).cos();
                cached_t = (morph * anim).clamp(0.0, 1.0);
                cached_frame = frame;
            }

            let level = cached_t * level_span;
            let lo = level.floor() as usize;
            let hi = (lo + 1).min(MORPH_LEVELS - 1);
            let frac = (level - lo as f64) as f32;
            let a = lo * stride + 2 * offset;
            let b = hi * stride + 2 * offset;

            let x = bank.samples[a] * (1.0 - frac) + bank.samples[b] * frac;
            let y_raw = bank.samples[a + 1] * (1.0 - frac) + bank.samples[b + 1] * frac;
            let y = if skew == 0 {
                y_raw
            } else {
                let len = MAX_SKEW + 1;
                delay[*delay_pos] = y_raw;
                let read = (*delay_pos + len - skew) % len;
                let delayed = delay[read];
                *delay_pos = (*delay_pos + 1) % len;
                delayed
            };

            pair[0] = x * exposure;
            pair[1] = y * exposure;
        }

        if transport.playing {
            *last_sample = start + n as i64;
        }
        Ok(out)
    }
}

/// The `morph` node the renderer drives, if the graph has one.
struct MorphTarget {
    id: String,
    mode: f64,
}

/// Compile `graph` and render [`MORPH_LEVELS`] frames for one frame rate.
fn build_bank(
    graph: &Graph,
    rate: FrameRate,
    fs: f64,
    morph: Option<&MorphTarget>,
) -> Result<Bank, RenderError> {
    let n_f = (fs / rate.fps()).round();
    // Reject rates that would make a bank absurd (a bogus `fs` must not abort on a huge
    // allocation); 4M samples per frame is far beyond any real host rate.
    if !n_f.is_finite() || !(2.0..=4_000_000.0).contains(&n_f) {
        return Err(RenderError::InvalidSampleRate);
    }
    let n = n_f as u32;
    let stride = 2 * n as usize;
    let cycle_frames = (rate.fps() * CYCLE_SECONDS).round().max(1.0) as i64;

    let registry = Registry::builtin();
    let mut plan = graph
        .compile(&registry)
        .map_err(|err| RenderError::Graph(err.to_string()))?;

    let mut samples = vec![0.0f32; MORPH_LEVELS * stride];
    for level in 0..MORPH_LEVELS {
        let t = level as f64 / (MORPH_LEVELS - 1) as f64;
        if let Some(target) = morph {
            // Replace only `t`; the mode comes from the graph, so a non-default mode
            // survives the sweep.
            plan.set_params(&target.id, &[t, target.mode])
                .map_err(|err| RenderError::Graph(err.to_string()))?;
        }
        let frame = plan
            .eval_frame(&FrameCtx::new(level as u64, n, fs))
            .map_err(|err| RenderError::Eval(err.to_string()))?;
        if frame.n != n || frame.xy.len() != stride {
            return Err(RenderError::FrameShape {
                level,
                expected: n,
                got: frame.n,
            });
        }
        let base = level * stride;
        for k in 0..n as usize {
            let x = frame.xy[2 * k];
            let y = frame.xy[2 * k + 1];
            samples[base + 2 * k] = if x.is_finite() {
                x.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            // `to_screen`: a reflection is invariant through the scanner, so flipping the
            // finished frame matches flipping the geometry before the scan.
            samples[base + 2 * k + 1] = if y.is_finite() {
                (-y).clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
    }

    Ok(Bank {
        n: n as usize,
        cycle_frames,
        samples,
    })
}

/// The demo source: Hershey "HI" -> `fit` -> `morph` (against a rotated, shrunk copy) ->
/// `scan`. The morph target is the same text, so the stroke correspondence is one-to-one;
/// `morph t = 0` is the plain "HI" of `crt_preview`, `t = 1` is the swung copy.
///
/// The y-flip that `crt_preview`'s `to_screen` applies is done when the finished frame is
/// copied into the bank (see the module docs), so the graph itself stays pure geometry.
pub fn demo_graph() -> Graph {
    let mut graph = Graph::new();
    let text = graph.add_node(Node::new("text", "text").with_text("HI"));
    let fit = graph.add_node(Node::new("fit", "fit").with_params(vec![0.15]));
    // tx, ty, rot_deg, sx, sy — a swung copy inside the scope face.
    let swing =
        graph.add_node(Node::new("swing", "transform").with_params(vec![0.0, 0.0, 22.0, 0.8, 0.8]));
    // t (driven per level), mode = 0 (pair: same text on both sides).
    let morph = graph.add_node(Node::new("morph", "morph").with_params(vec![0.0, 0.0]));
    let scan = graph.add_node(Node::new("scan", "scan"));
    graph.connect((text, 0), (fit, 0));
    graph.connect((fit, 0), (swing, 0));
    graph.connect((fit, 0), (morph, 0));
    graph.connect((swing, 0), (morph, 1));
    graph.connect((morph, 0), (scan, 0));
    graph
}
