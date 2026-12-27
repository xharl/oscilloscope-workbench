//! `owb-plug` — the oscilloscope workbench as a CLAP instrument.
//!
//! The plugin renders the workbench's frame stream as stereo audio: left = X, right = Y,
//! so a DAW track *is* the scope's deflection signal. The frame index comes from the host
//! transport (beats -> seconds -> samples at the host rate), never from a wall clock, and
//! the whole audio path is precomputed at `initialize` so `process` does no allocation,
//! locking or logging.
//!
//! ```text
//! owb_graph::Graph (Hershey "HI" -> fit -> morph -> scan)
//! |
//! |  Renderer::new  (initialize: compile + render 17 morph levels x 2 frame rates)
//! v
//! precomputed X/Y sample banks
//! |
//! |  Renderer::render_block  (process: transport -> frame/offset, blend, gain)
//! v
//! stereo buffer  (L = X, R = Y)
//! ```
//!
//! # Loading it in a host
//!
//! ```text
//! cargo build -p owb-plug --release
//! cp target/release/libowb_plug.so ~/.clap/owb-plug.clap
//! ```
//!
//! Any CLAP host should list it as an instrument (no input ports, stereo output).
//!
//! # Why the graph is evaluated up front
//!
//! `owb_graph::Plan::eval_frame` allocates (the scanner builds vectors), so it cannot run
//! in `process`. Everything that depends on the graph is therefore built in
//! [`Renderer::new`]: 17 morph levels for each of the 30 and 60 fps banks. At runtime only
//! `FrameRate`, `Exposure`, `Morph Amount` and `Skew` change, and none of them needs a
//! rebuild — the frame rate picks a bank, the morph amount picks a blend between two
//! precomputed levels, exposure is a gain and skew is a fixed-size delay line.

use std::sync::Arc;

use nih_plug::prelude::*;
use owb_graph::Graph;

mod params;
mod renderer;

#[cfg(test)]
mod tests;

pub use params::OwbParams;
pub use renderer::{
    demo_graph, Controls, FrameRate, RenderError, Renderer, TransportState, DEFAULT_MAX_BLOCK,
    FRAME_RATES, MAX_SKEW, MORPH_LEVELS,
};

/// The instrument. `params` are shared with the (headless) host, `graph` is the source the
/// renderer is compiled from, and `renderer` only exists between `initialize` and
/// `deactivate`.
pub struct OwbPlugin {
    params: Arc<OwbParams>,
    graph: Graph,
    renderer: Option<Renderer>,
}

impl Default for OwbPlugin {
    fn default() -> Self {
        Self {
            params: Arc::new(OwbParams::default()),
            graph: demo_graph(),
            renderer: None,
        }
    }
}

impl Plugin for OwbPlugin {
    const NAME: &'static str = "OWB Scope";
    const VENDOR: &'static str = "OWB";
    const URL: &'static str = "https://github.com/xharl/oscilloscope-workbench";
    const EMAIL: &'static str = "noreply@example.com";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    /// Instrument: no input ports, stereo output.
    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[AudioIOLayout {
        main_input_channels: None,
        main_output_channels: NonZeroU32::new(2),
        ..AudioIOLayout::const_default()
    }];

    const MIDI_INPUT: MidiConfig = MidiConfig::None;
    const MIDI_OUTPUT: MidiConfig = MidiConfig::None;
    const SAMPLE_ACCURATE_AUTOMATION: bool = false;

    type SysExMessage = ();
    type BackgroundTask = ();

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    /// Build the precomputed banks for this sample rate. Allocation is fine here; `process`
    /// is where it is not.
    fn initialize(
        &mut self,
        _audio_io_layout: &AudioIOLayout,
        buffer_config: &BufferConfig,
        _context: &mut impl InitContext<Self>,
    ) -> bool {
        match Renderer::new(&self.graph, buffer_config.sample_rate as f64) {
            Ok(mut renderer) => {
                renderer.reserve(buffer_config.max_buffer_size as usize);
                self.renderer = Some(renderer);
                true
            }
            Err(_) => {
                self.renderer = None;
                false
            }
        }
    }

    /// Clear the transport cursor and the skew delay line. No allocation.
    fn reset(&mut self) {
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.reset();
        }
    }

    /// Audio thread: read the four controls (atomic loads), map the transport to a sample
    /// position and copy the renderer's precomputed output into the host buffer.
    fn process(
        &mut self,
        buffer: &mut Buffer,
        _aux: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        let transport = context.transport();
        let state = TransportState {
            playing: transport.playing,
            tempo: transport.tempo.unwrap_or(120.0),
            beat: transport.pos_beats(),
        };
        let controls = self.params.controls();
        let n = buffer.samples();

        match self.renderer.as_mut() {
            Some(renderer) => {
                match renderer.render_block(state, controls, n) {
                    Ok(samples) => {
                        for (frame, xy) in buffer.iter_samples().zip(samples.chunks_exact(2)) {
                            for (channel, value) in frame.into_iter().zip(xy.iter()) {
                                *channel = *value;
                            }
                        }
                    }
                    Err(_) => {
                        for channel in buffer.as_slice() {
                            for sample in channel.iter_mut() {
                                *sample = 0.0;
                            }
                        }
                    }
                }
                ProcessStatus::Normal
            }
            // Not initialized (or initialization failed): stay silent rather than panic.
            None => {
                for channel in buffer.as_slice() {
                    for sample in channel.iter_mut() {
                        *sample = 0.0;
                    }
                }
                ProcessStatus::Normal
            }
        }
    }

    fn deactivate(&mut self) {
        // Dropping the banks here is the documented place for deallocation.
        self.renderer = None;
    }
}

impl ClapPlugin for OwbPlugin {
    const CLAP_ID: &'static str = "com.owb.owb-plug";
    const CLAP_DESCRIPTION: Option<&'static str> =
        Some("The oscilloscope workbench as a stereo XY instrument (L = X, R = Y)");
    const CLAP_MANUAL_URL: Option<&'static str> = Some(Self::URL);
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = &[
        ClapFeature::Instrument,
        ClapFeature::Synthesizer,
        ClapFeature::Stereo,
    ];
}

nih_export_clap!(OwbPlugin);
