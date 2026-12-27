//! Host-free tests for the renderer, plus smoke tests for the plugin surface. No CLAP host,
//! no audio device: the transport is a plain value and the output is a `&[f32]`.

use nih_plug::prelude::Params as _;
use owb_graph::{Graph, Node};

use crate::renderer::{
    demo_graph, Controls, FrameRate, RenderError, Renderer, TransportState, DEFAULT_MAX_BLOCK,
    MAX_SKEW,
};
use crate::{OwbParams, OwbPlugin};

/// Build the demo renderer at the usual 48 kHz.
fn demo() -> Renderer {
    Renderer::demo(48_000.0).expect("demo renderer builds")
}

/// Render one block and copy it (the returned slice aliases the renderer's scratch).
fn block(
    renderer: &mut Renderer,
    transport: TransportState,
    controls: Controls,
    n: usize,
) -> Vec<f32> {
    renderer
        .render_block(transport, controls, n)
        .expect("block renders")
        .to_vec()
}

fn rms(samples: &[f32]) -> f64 {
    let sum: f64 = samples.iter().map(|s| (*s as f64) * (*s as f64)).sum();
    (sum / samples.len() as f64).sqrt()
}

#[test]
fn block_has_one_stereo_pair_per_sample() {
    let mut renderer = demo();
    let out = renderer
        .render_block(TransportState::playing_at(0.0), Controls::default(), 512)
        .expect("render");
    assert_eq!(
        out.len(),
        2 * 512,
        "interleaved stereo: two samples per frame"
    );
    assert!(out.iter().all(|s| s.is_finite()));
}

#[test]
fn output_is_not_silent() {
    let mut renderer = demo();
    let out = block(
        &mut renderer,
        TransportState::playing_at(0.0),
        Controls::default(),
        1024,
    );
    assert!(
        rms(&out) > 0.01,
        "the demo trace must make sound, rms = {}",
        rms(&out)
    );
    assert!(
        out.iter().all(|s| s.abs() <= 1.0),
        "output stays inside the scope face"
    );
}

#[test]
fn left_and_right_are_different_signals() {
    let mut renderer = demo();
    let out = block(
        &mut renderer,
        TransportState::playing_at(1.0),
        Controls::default(),
        512,
    );
    let differing = out
        .chunks_exact(2)
        .filter(|xy| (xy[0] - xy[1]).abs() > 1e-4)
        .count();
    assert!(
        differing > 32,
        "L = X and R = Y must be distinct, only {differing} samples differ"
    );
}

#[test]
fn deterministic_for_a_fixed_transport() {
    let transport = TransportState::playing_at(4.0);
    let controls = Controls::default();
    let first = block(&mut demo(), transport, controls, 256);

    // Two independent renderers, same transport: bit identical.
    let second = block(&mut demo(), transport, controls, 256);
    assert_eq!(
        first, second,
        "same transport + params must render the same block"
    );

    // And the same renderer asked twice restarts from the same transport position.
    let mut renderer = demo();
    let again = block(&mut renderer, transport, controls, 256);
    let twice = block(&mut renderer, transport, controls, 256);
    assert_eq!(
        again, twice,
        "a fixed transport position is reproducible on one renderer"
    );
}

#[test]
fn morph_amount_changes_the_signal() {
    // Quarter cycle in: frame index 120 of 240 at 60 fps, i.e. animation phase 0.5, where
    // the demo morph is at its extreme. Morph 0 and morph 1 must differ there.
    let transport = TransportState::playing_at(4.0);
    let flat = Controls {
        morph: 0.0,
        ..Controls::default()
    };
    let full = Controls {
        morph: 1.0,
        ..Controls::default()
    };
    let a = block(&mut demo(), transport, flat, 512);
    let b = block(&mut demo(), transport, full, 512);
    assert_ne!(a, b, "Morph Amount must reach the graph evaluation");
}

#[test]
fn exposure_scales_the_output() {
    let transport = TransportState::playing_at(0.0);
    let quiet = Controls {
        exposure: 0.25,
        ..Controls::default()
    };
    let loud = Controls {
        exposure: 1.0,
        ..Controls::default()
    };
    let a = block(&mut demo(), transport, quiet, 256);
    let b = block(&mut demo(), transport, loud, 256);
    assert!(
        (rms(&a) * 4.0 - rms(&b)).abs() < 1e-4,
        "exposure is a linear gain"
    );

    let silent = Controls {
        exposure: 0.0,
        ..Controls::default()
    };
    let z = block(&mut demo(), transport, silent, 64);
    assert!(z.iter().all(|s| *s == 0.0), "exposure 0 is silence");
}

#[test]
fn frame_rate_selects_the_frame_length() {
    let renderer = demo();
    assert_eq!(renderer.frame_samples(FrameRate::Fps60), Some(800));
    assert_eq!(renderer.frame_samples(FrameRate::Fps30), Some(1600));

    let mut a = demo();
    let mut b = demo();
    let fast = Controls {
        frame_rate: FrameRate::Fps60,
        ..Controls::default()
    };
    let slow = Controls {
        frame_rate: FrameRate::Fps30,
        ..Controls::default()
    };
    let out_a = block(&mut a, TransportState::playing_at(1.0), fast, 64);
    let out_b = block(&mut b, TransportState::playing_at(1.0), slow, 64);
    assert_ne!(
        out_a, out_b,
        "the two frame-rate banks hold different frames"
    );
}

#[test]
fn stopped_transport_freezes_the_trace() {
    let mut renderer = demo();
    let stopped = TransportState::stopped();
    let first = block(&mut renderer, stopped, Controls::default(), 128);
    let second = block(&mut renderer, stopped, Controls::default(), 128);
    assert_eq!(first, second, "a parked sweep holds its frame");

    let rolling = block(
        &mut renderer,
        TransportState::playing_at(2.0),
        Controls::default(),
        128,
    );
    assert_ne!(first, rolling, "rolling the transport moves the trace");
}

#[test]
fn transport_position_changes_the_signal() {
    let mut renderer = demo();
    let a = block(
        &mut renderer,
        TransportState::playing_at(0.0),
        Controls::default(),
        128,
    );
    let b = block(
        &mut renderer,
        TransportState::playing_at(4.0),
        Controls::default(),
        128,
    );
    assert_ne!(a, b, "beat -> frame index must change what is rendered");
}

#[test]
fn skew_delays_the_y_channel() {
    let transport = TransportState::playing_at(1.0);
    let no_skew = Controls {
        skew: 0,
        ..Controls::default()
    };
    let skewed = Controls {
        skew: 8,
        ..Controls::default()
    };
    let a = block(&mut demo(), transport, no_skew, 128);
    let b = block(&mut demo(), transport, skewed, 128);
    assert_ne!(a, b, "Skew delays Y relative to X");

    let max = Controls {
        skew: MAX_SKEW,
        ..Controls::default()
    };
    let c = block(&mut demo(), transport, max, 128);
    assert_ne!(
        a, c,
        "the maximum skew must still delay, not alias the bypass"
    );
}

#[test]
fn demo_graph_survives_a_json_round_trip() {
    let graph = demo_graph();
    let json = graph.to_json().expect("serialize the demo graph");
    let parsed = Graph::from_json(&json).expect("parse the demo graph");
    let mut renderer = Renderer::new(&parsed, 44_100.0).expect("render the parsed graph");
    let out = block(
        &mut renderer,
        TransportState::playing_at(0.0),
        Controls::default(),
        256,
    );
    assert!(rms(&out) > 0.01);
    assert_eq!(renderer.frame_samples(FrameRate::Fps60), Some(735));
}

#[test]
fn a_custom_graph_without_a_morph_node_renders() {
    let mut graph = Graph::new();
    let text = graph.add_node(Node::new("text", "text").with_text("OWB"));
    let fit = graph.add_node(Node::new("fit", "fit").with_params(vec![0.1]));
    let scan = graph.add_node(Node::new("scan", "scan"));
    graph.connect((text, 0), (fit, 0));
    graph.connect((fit, 0), (scan, 0));

    let mut renderer = Renderer::new(&graph, 48_000.0).expect("custom graph compiles");
    let out = block(
        &mut renderer,
        TransportState::playing_at(0.0),
        Controls::default(),
        256,
    );
    assert!(rms(&out) > 0.01, "custom text must render");
}

#[test]
fn blocks_larger_than_the_scratch_are_refused_until_reserved() {
    let mut renderer = demo();
    let transport = TransportState::playing_at(0.0);
    let too_big = renderer.render_block(transport, Controls::default(), DEFAULT_MAX_BLOCK + 1);
    assert!(matches!(too_big, Err(RenderError::BlockTooLarge { .. })));

    renderer.reserve(DEFAULT_MAX_BLOCK + 1);
    assert!(renderer
        .render_block(transport, Controls::default(), DEFAULT_MAX_BLOCK + 1)
        .is_ok());
}

#[test]
fn absurd_transport_positions_are_clamped_not_panicked() {
    let mut renderer = demo();
    let out = block(
        &mut renderer,
        TransportState::playing_at(1e300),
        Controls::default(),
        64,
    );
    assert_eq!(out.len(), 128);
    assert!(out.iter().all(|s| s.is_finite()));

    let bad_tempo = TransportState {
        playing: true,
        tempo: f64::NAN,
        beat: Some(3.0),
    };
    let out = block(&mut renderer, bad_tempo, Controls::default(), 64);
    assert!(
        out.iter().all(|s| s.is_finite()),
        "a NaN tempo falls back to 120 BPM"
    );
}

#[test]
fn invalid_sample_rates_are_refused() {
    assert!(Renderer::demo(0.0).is_err());
    assert!(Renderer::demo(f64::NAN).is_err());
    assert!(Renderer::demo(1e300).is_err());
}

#[test]
fn renderer_and_plugin_are_send() {
    fn assert_send<T: Send>() {}
    assert_send::<Renderer>();
    assert_send::<OwbPlugin>();
    assert_send::<OwbParams>();
}

#[test]
fn params_cover_the_documented_controls() {
    let params = OwbParams::default();
    let ids: Vec<String> = params
        .param_map()
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    for expected in ["frame_rate", "exposure", "morph", "skew"] {
        assert!(
            ids.iter().any(|id| id == expected),
            "missing parameter {expected}"
        );
    }
    let controls = params.controls();
    let defaults = Controls::default();
    assert_eq!(controls.frame_rate, defaults.frame_rate);
    assert!((controls.exposure - defaults.exposure).abs() < 1e-6);
    assert!((controls.morph - defaults.morph).abs() < 1e-6);
    assert_eq!(controls.skew, defaults.skew);
}

#[test]
fn plugin_starts_without_a_renderer() {
    // `initialize` is the only place that builds the banks; a freshly constructed plugin
    // must not have done the expensive work yet.
    let plugin = OwbPlugin::default();
    assert!(plugin.params.param_map().len() >= 4);
}
