//! Host-free tests for the show shell: ring round trips, the bitwise pass-through and the
//! plugin surface. No CLAP host, no audio device: the buffers are plain `Vec<f32>`s and the
//! plugin's `process` body is the free function [`crate::process_block`].

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nih_plug::prelude::{
    IntParam, IntRange, MidiConfig, Param as _, ParamPtr, Params as _, Plugin,
};
use owb_control::midi::MidiMsg;
use owb_control::osc::OscMessage;
use owb_params::{table, ParamClass};
use owb_project::{AudioEvent, AudioKind};
use owb_react::{AudioBridge, BridgeSettings, TapFrame, TapSettings};

use crate::ring::Ring;
use crate::{
    host_control_change, host_note_off, host_note_on, pass_through, process_block, unit_to_midi_u7,
    OwbShowPlug, PreviewSettings, ScopePreview, SharedClock, ShowClock, ShowHost, ShowParams,
    ShowPreview, TapConsumer, TapState, TransportView, DEFAULT_FRAMES, DEFAULT_PREVIEW_FPS,
    DEFAULT_PREVIEW_RASTER, DEFAULT_SAMPLE_CAPACITY, HOST_PARAM_COUNT, SHOW_PARAM_IDS,
    STATE_OWB_KEY, STATE_PREVIEW_KEY, STATE_TAP_KEY,
};

/// Deterministic signal with awkward bit patterns: signed zeros, extremes, a subnormal and
/// a quiet NaN with a payload — all of which must survive the pass-through bit for bit.
fn test_signal(n: usize) -> Vec<f32> {
    const EDGE: [u32; 8] = [
        0x0000_0000, // +0.0
        0x8000_0000, // -0.0
        0x3f80_0000, // 1.0
        0xbf80_0000, // -1.0
        0x0000_0001, // smallest subnormal
        0x0080_0000, // f32::MIN_POSITIVE
        0x7f7f_ffff, // f32::MAX
        0x7fc0_1234, // quiet NaN with a payload
    ];
    (0..n)
        .map(|i| {
            if i < EDGE.len() {
                f32::from_bits(EDGE[i])
            } else {
                // Distinct finite values spread over a few octaves, alternating sign.
                let mag = f32::from_bits(0x3f80_0000 | ((i as u32 * 997) & 0x007f_ffff));
                if i % 2 == 0 {
                    mag
                } else {
                    -mag
                }
            }
        })
        .collect()
}

/// Bit patterns, so `-0.0` vs `0.0` and NaN payloads compare exactly.
fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|sample| sample.to_bits()).collect()
}

#[test]
fn ring_round_trip_single_thread() {
    let ring = Ring::new(16);
    assert_eq!(ring.capacity(), 16);
    let data = test_signal(10);

    assert_eq!(
        ring.push_slice(&data),
        10,
        "ten samples fit an empty 16-slot ring"
    );
    assert_eq!(ring.len(), 10);
    assert_eq!(ring.drops(), 0);

    let mut out = vec![0.0f32; 10];
    assert_eq!(ring.pop_into(&mut out), 10);
    assert_eq!(bits(&out), bits(&data), "samples come back bit for bit");
    assert_eq!(ring.len(), 0);
    assert!(ring.is_empty());
}

#[test]
fn ring_pop_returns_zero_when_empty() {
    let ring = Ring::new(8);
    let mut out = vec![0.25f32; 4];
    assert_eq!(ring.pop_into(&mut out), 0, "an empty ring pops nothing");
    assert!(
        out.iter().all(|sample| *sample == 0.25),
        "an empty pop must not touch the caller's buffer"
    );
}

#[test]
fn ring_pop_leaves_the_remainder_queued() {
    let ring = Ring::new(16);
    let data = test_signal(10);
    assert_eq!(ring.push_slice(&data), 10);

    let mut first = vec![0.0f32; 4];
    assert_eq!(ring.pop_into(&mut first), 4, "what fits is popped");
    assert_eq!(bits(&first), bits(&data[..4]));
    assert_eq!(ring.len(), 6, "what did not fit stays queued");

    let mut rest = vec![0.0f32; 8];
    assert_eq!(ring.pop_into(&mut rest), 6);
    assert_eq!(bits(&rest[..6]), bits(&data[4..]));
    assert!(ring.is_empty());
}

#[test]
fn ring_wraps_around_and_keeps_fifo_order() {
    let ring = Ring::new(8);

    // Ten push/pop rounds of four samples: head and tail wrap five times over.
    for k in 0..10usize {
        let chunk: Vec<f32> = (0..4).map(|i| (k * 4 + i) as f32 * 0.5 - 7.0).collect();
        assert_eq!(ring.push_slice(&chunk), 4, "round {k} fits");
        let mut out = vec![0.0f32; 4];
        assert_eq!(ring.pop_into(&mut out), 4, "round {k} drains");
        assert_eq!(bits(&out), bits(&chunk), "round {k} lost FIFO order");
        assert!(ring.is_empty());
    }

    // Fill to the brim, rotate one slot, refill: order must survive the wrap.
    let fill: Vec<f32> = (0..8).map(|i| i as f32).collect();
    assert_eq!(ring.push_slice(&fill), 8);
    let mut one = [0.0f32; 1];
    assert_eq!(ring.pop_into(&mut one), 1);
    assert_eq!(one[0], 0.0);
    assert_eq!(
        ring.push_slice(&[8.0]),
        1,
        "the slot freed at the head is reusable"
    );
    let mut rest = vec![0.0f32; 8];
    assert_eq!(ring.pop_into(&mut rest), 8);
    assert_eq!(rest, vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
}

#[test]
fn ring_overflow_drops_are_counted() {
    let ring = Ring::new(8);
    let data: Vec<f32> = (0..12).map(|i| i as f32).collect();

    assert_eq!(ring.push_slice(&data), 8, "only what fits is accepted");
    assert_eq!(
        ring.drops(),
        4,
        "the four samples that did not fit are counted"
    );
    assert_eq!(ring.len(), 8, "the ring stays full, it never blocks");

    let mut out = vec![-1.0f32; 8];
    assert_eq!(ring.pop_into(&mut out), 8);
    assert_eq!(
        out,
        (0..8).map(|i| i as f32).collect::<Vec<_>>(),
        "the newest samples were the ones dropped"
    );
}

#[test]
fn ring_interleaved_push_keeps_frames_whole() {
    // 8 slots = 4 stereo frames.
    let ring = Ring::new(8);
    let left: Vec<f32> = vec![1.0, 2.0, 3.0, 4.0, 5.0];
    let right: Vec<f32> = vec![-1.0, -2.0, -3.0, -4.0, -5.0];

    assert_eq!(ring.push_interleaved(&left, &right), 8, "four frames fit");
    assert_eq!(
        ring.drops(),
        2,
        "the fifth frame (two samples) is dropped, not half-written"
    );

    let mut out = vec![0.0f32; 8];
    assert_eq!(ring.pop_into(&mut out), 8);
    assert_eq!(out, vec![1.0, -1.0, 2.0, -2.0, 3.0, -3.0, 4.0, -4.0]);
}

#[test]
fn ring_clear_empties_the_queue() {
    let ring = Ring::new(8);
    assert_eq!(ring.push_slice(&[1.0, 2.0, 3.0]), 3);
    ring.clear();
    assert_eq!(ring.len(), 0);
    assert!(ring.is_empty());

    let mut out = vec![0.0f32; 4];
    assert_eq!(
        ring.pop_into(&mut out),
        0,
        "nothing is left to pop after clear"
    );

    // The ring is usable again from the start.
    assert_eq!(ring.push_slice(&[4.0, 5.0]), 2);
    let mut again = [0.0f32; 2];
    assert_eq!(ring.pop_into(&mut again), 2);
    assert_eq!(again, [4.0, 5.0]);
}

#[test]
fn ring_capacity_is_a_power_of_two() {
    assert_eq!(Ring::new(100).capacity(), 128);
    assert_eq!(Ring::new(0).capacity(), 2);
    assert_eq!(Ring::new(1).capacity(), 2);

    let ring = Ring::default();
    assert_eq!(DEFAULT_FRAMES, 1 << 16);
    assert_eq!(DEFAULT_SAMPLE_CAPACITY, 1 << 17);
    assert_eq!(ring.capacity(), DEFAULT_SAMPLE_CAPACITY);
    assert_eq!(
        ring.capacity().count_ones(),
        1,
        "capacity is a power of two"
    );
    assert_eq!(ring.len(), 0);
    assert!(ring.is_empty());
    assert_eq!(ring.drops(), 0);
}

#[test]
fn no_allocation_drops_or_blocks() {
    // No allocation is asserted by construction: the slots are allocated in `Ring::new` and
    // `push_*` / `pop_into` only store and load atomics (see `ring.rs`). What is checked
    // here is the never-blocking contract of the audio side.
    let ring = Ring::new(64);
    let block = test_signal(64);

    assert_eq!(
        ring.push_slice(&block),
        64,
        "an empty ring takes the whole requested slice"
    );
    assert_eq!(ring.drops(), 0, "nothing is dropped when there is room");
    assert_eq!(
        ring.push_slice(&block),
        0,
        "a full ring refuses instead of blocking"
    );
    assert_eq!(
        ring.drops(),
        64,
        "the refused samples are counted, not waited on"
    );

    let mut out = vec![0.0f32; 64];
    assert_eq!(ring.pop_into(&mut out), 64);
    assert_eq!(bits(&out), bits(&block), "the accepted block is intact");
    assert_eq!(
        ring.push_slice(&block),
        64,
        "space freed by the consumer is reusable"
    );
}

#[test]
fn pass_through_is_bitwise_identical() {
    let frames = 512;
    let left = test_signal(frames);
    let right: Vec<f32> = test_signal(frames).into_iter().rev().collect();
    let input: [&[f32]; 2] = [&left, &right];

    let mut output_left = vec![0.0f32; frames];
    let mut output_right = vec![-7.5f32; frames];
    let ring = Ring::new(DEFAULT_SAMPLE_CAPACITY);

    let pushed = {
        let mut output: [&mut [f32]; 2] = [&mut output_left, &mut output_right];
        pass_through(&ring, &input, &mut output)
    };

    assert_eq!(pushed, frames * 2, "the whole stereo block fits the ring");
    assert_eq!(
        bits(&output_left),
        bits(&left),
        "left output must equal left input bit for bit"
    );
    assert_eq!(
        bits(&output_right),
        bits(&right),
        "right output must equal right input bit for bit"
    );
}

#[test]
fn ring_receives_the_same_samples() {
    let frames = 256;
    let mut left = test_signal(frames);
    let mut right: Vec<f32> = test_signal(frames).into_iter().rev().collect();
    let before_left = bits(&left);
    let before_right = bits(&right);
    let ring = Ring::new(DEFAULT_SAMPLE_CAPACITY);

    let pushed = {
        let mut channels: [&mut [f32]; 2] = [&mut left, &mut right];
        process_block(&ring, &mut channels)
    };

    assert_eq!(pushed, frames * 2);
    assert_eq!(
        bits(&left),
        before_left,
        "process_block must leave the host buffer untouched (the in-place pass-through)"
    );
    assert_eq!(bits(&right), before_right);

    let mut popped = vec![0.0f32; frames * 2];
    assert_eq!(ring.pop_into(&mut popped), frames * 2);
    let expected: Vec<u32> = (0..frames)
        .flat_map(|i| [left[i].to_bits(), right[i].to_bits()])
        .collect();
    assert_eq!(
        bits(&popped),
        expected,
        "the ring holds the stereo pair interleaved [L0, R0, L1, R1, ...]"
    );
    assert_eq!(ring.drops(), 0);
}

#[test]
fn ring_and_plugin_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Ring>();
    assert_send_sync::<OwbShowPlug>();
    assert_send_sync::<ShowParams>();
}

/// The ids the struct actually installs, in `param_map()` order.
fn installed_ids(params: &ShowParams) -> Vec<String> {
    params
        .param_map()
        .into_iter()
        .map(|(id, _, _)| id)
        .collect()
}

#[test]
fn host_params_equal_the_registry_query() {
    let params = ShowParams::default();
    let installed = installed_ids(&params);
    let expected: Vec<String> = table::registry()
        .host_params_show()
        .map(|spec| spec.id.to_string())
        .collect();

    assert_eq!(
        installed.len(),
        HOST_PARAM_COUNT,
        "the struct installs exactly HOST_PARAM_COUNT parameters"
    );
    assert_eq!(
        expected.len(),
        HOST_PARAM_COUNT,
        "the registry query returns exactly HOST_PARAM_COUNT entries"
    );
    assert_eq!(
        installed, expected,
        "ShowParams must be the registry's host_params_show() list, in order"
    );
    let expected_ids: Vec<String> = SHOW_PARAM_IDS.iter().map(|id| id.to_string()).collect();
    assert_eq!(
        installed, expected_ids,
        "exactly show.scene plus the five momentary verbs, in registry order"
    );
}

#[test]
fn no_screen_or_foreign_param_is_a_host_param() {
    let registry = table::registry();
    let params = ShowParams::default();
    let ids = installed_ids(&params);

    for id in &ids {
        let spec = registry
            .get(id)
            .unwrap_or_else(|| panic!("{id} is installed but missing from the registry"));
        assert_eq!(
            spec.class,
            ParamClass::Verb,
            "{id} must be a Verb parameter, not {}",
            spec.class
        );
        assert!(id.starts_with("show."), "{id} must be a show.* verb");
        for prefix in ["look.", "inst.", "morph."] {
            assert!(
                !id.starts_with(prefix),
                "{id} must not be a {prefix} parameter"
            );
        }
    }

    // Screen-class, instrument signal-class and look/morph ids are never host parameters
    // of the show plugin.
    for forbidden in [
        "look.exposure",
        "look.kind",
        "inst.gain",
        "inst.glide",
        "morph.t",
        "morph.mode",
        "profile.kind",
        "render.raster",
        "scan.blanking",
        "source.height",
    ] {
        assert!(
            !ids.iter().any(|id| id == forbidden),
            "{forbidden} must not be installed as a host parameter"
        );
    }
    for spec in registry
        .specs()
        .iter()
        .filter(|spec| spec.class != ParamClass::Verb)
    {
        assert!(
            !ids.iter().any(|id| id == spec.id),
            "{} ({}) must not be installed as a host parameter",
            spec.id,
            spec.class
        );
    }
    for spec in registry
        .specs()
        .iter()
        .filter(|spec| !spec.id.starts_with("show."))
    {
        assert!(
            !ids.iter().any(|id| id == spec.id),
            "{} is not a show.* verb and must not be installed",
            spec.id
        );
    }
}

#[test]
fn host_params_match_the_registry_specs() {
    let registry = table::registry();
    let params = ShowParams::default();

    for (id, pointer, _) in params.param_map() {
        let spec = registry
            .get(&id)
            .unwrap_or_else(|| panic!("{id} is installed but missing from the registry"));
        if spec.step >= 1.0 {
            assert!(
                matches!(pointer, ParamPtr::IntParam(_)),
                "{id} has step {} so it must be an IntParam",
                spec.step
            );
        } else {
            assert!(
                matches!(pointer, ParamPtr::FloatParam(_)),
                "{id} has step {} so it must be a FloatParam",
                spec.step
            );
        }
    }

    let installed: [(&str, &IntParam); HOST_PARAM_COUNT] = [
        ("show.scene", &params.show_scene),
        ("show.next", &params.show_next),
        ("show.prev", &params.show_prev),
        ("show.go", &params.show_go),
        ("show.hold", &params.show_hold),
        ("show.resume", &params.show_resume),
    ];
    for (id, param) in installed {
        let spec = registry
            .get(id)
            .unwrap_or_else(|| panic!("{id} is missing from the registry"));
        assert_eq!(
            param.name(),
            spec.label,
            "{id} label must come from the spec"
        );
        assert_eq!(param.unit(), spec.unit, "{id} unit must come from the spec");
        assert_eq!(
            param.value(),
            spec.default as i32,
            "{id} default must come from the spec"
        );
        match param.range() {
            IntRange::Linear { min, max } => assert_eq!(
                (min, max),
                (spec.min as i32, spec.max as i32),
                "{id} range must come from the spec"
            ),
            other => panic!("{id} must have a linear int range, got {other:?}"),
        }
    }

    // `show.scene` is the stepped selector over SHOW_SCENES (16 values); the five verbs
    // are momentary 0/1.
    match params.show_scene.range() {
        IntRange::Linear { min, max } => assert_eq!((min, max), (0, 15)),
        other => panic!("show.scene must have a linear int range, got {other:?}"),
    }
    for (id, param) in [
        ("show.next", &params.show_next),
        ("show.prev", &params.show_prev),
        ("show.go", &params.show_go),
        ("show.hold", &params.show_hold),
        ("show.resume", &params.show_resume),
    ] {
        match param.range() {
            IntRange::Linear { min, max } => {
                assert_eq!((min, max), (0, 1), "{id} is a momentary 0/1 verb")
            }
            other => panic!("{id} must have a linear int range, got {other:?}"),
        }
        assert_eq!(param.value(), 0, "{id} starts released");
    }
}

#[test]
fn show_param_accessors_read_the_verb_values() {
    let mut params = ShowParams::default();
    assert_eq!(
        params.scene_selector(),
        0,
        "default scene selector is step 0"
    );
    for id in [
        "show.next",
        "show.prev",
        "show.go",
        "show.hold",
        "show.resume",
    ] {
        assert!(!params.momentary(id), "{id} starts released");
    }
    assert!(
        !params.momentary("show.scene"),
        "the scene selector is not a momentary verb"
    );
    assert!(
        !params.momentary("look.exposure"),
        "unknown ids are not pressed"
    );

    // Simulate host-held values through the public parameter fields (the host writes them
    // through the ParamPtrs returned by `param_map`).
    params.show_scene = IntParam::new("Scene", 5, IntRange::Linear { min: 0, max: 15 });
    params.show_next = IntParam::new("Next", 1, IntRange::Linear { min: 0, max: 1 });
    params.show_hold = IntParam::new("Hold", 1, IntRange::Linear { min: 0, max: 1 });
    assert_eq!(params.scene_selector(), 5);
    assert!(params.momentary("show.next"));
    assert!(!params.momentary("show.prev"));
    assert!(params.momentary("show.hold"));
    assert!(!params.momentary("show.resume"));
}

#[test]
fn plugin_surface_is_a_stereo_effect() {
    assert_eq!(OwbShowPlug::NAME, "OWB Show");
    assert_eq!(OwbShowPlug::MIDI_INPUT, MidiConfig::MidiCCs);
    assert_eq!(OwbShowPlug::MIDI_OUTPUT, MidiConfig::None);

    let layout = &OwbShowPlug::AUDIO_IO_LAYOUTS[0];
    assert_eq!(
        layout.main_input_channels.map(|channels| channels.get()),
        Some(2),
        "the show plugin taps a stereo input"
    );
    assert_eq!(
        layout.main_output_channels.map(|channels| channels.get()),
        Some(2),
        "and passes a stereo output through"
    );

    let plugin = OwbShowPlug::default();
    assert_eq!(plugin.ring().capacity(), DEFAULT_SAMPLE_CAPACITY);
    assert_eq!(
        plugin.params().param_map().len(),
        HOST_PARAM_COUNT,
        "the plugin installs exactly the six show.* host parameters"
    );
}

// --- host transport → show clock -----------------------------------------------

fn transport(
    playing: bool,
    tempo: Option<f64>,
    pos_beats: Option<f64>,
    time_sig_num: Option<i32>,
    sample_rate: f32,
) -> TransportView {
    TransportView {
        playing,
        tempo,
        pos_beats,
        time_sig_num,
        sample_rate,
    }
}

fn close(actual: f64, expected: f64, what: &str) {
    assert!(
        (actual - expected).abs() <= 1e-12,
        "{what}: expected {expected}, got {actual}"
    );
}

#[test]
fn from_transport_uses_host_position_and_tempo() {
    let clock = ShowClock::from_transport(
        transport(true, Some(140.0), Some(12.5), Some(3), 44_100.0),
        96.0,
    );
    assert!(clock.playing, "host playing wins");
    assert_eq!(clock.tempo_bpm, 140.0, "host tempo wins over the show bpm");
    assert_eq!(clock.beat, 12.5, "beat is the host position at sample 0");
    assert_eq!(clock.sample_rate, 44_100.0);
    assert_eq!(clock.bar_beats, 3.0, "bar length is the time-sig numerator");
}

#[test]
fn from_transport_falls_back_to_the_show_bpm() {
    let clock = ShowClock::from_transport(transport(true, None, None, None, 48_000.0), 96.0);
    assert_eq!(
        clock.tempo_bpm, 96.0,
        "no host tempo uses the show's fallback bpm"
    );
    assert_eq!(clock.beat, 0.0, "no host position starts at beat 0");
    assert_eq!(clock.bar_beats, 4.0, "unknown time signature is 4/4");
}

#[test]
fn pos_beats_absent_free_runs_from_the_running_beat() {
    let view = transport(true, Some(120.0), None, Some(4), 48_000.0);
    let mut clock = ShowClock::from_transport_continuing(view, 120.0, 7.25);
    assert_eq!(
        clock.beat, 7.25,
        "without a host position the clock continues from the running beat"
    );

    clock.advance(512);
    let after_first = clock.beat;
    close(
        after_first,
        7.25 + 512.0 * 120.0 / 60.0 / 48_000.0,
        "free-run advances by the block length",
    );

    let mut next = ShowClock::from_transport_continuing(
        transport(true, Some(120.0), None, Some(4), 48_000.0),
        120.0,
        after_first,
    );
    assert_eq!(
        next.beat, after_first,
        "the second block continues the beat"
    );
    next.advance(512);
    close(
        next.beat,
        7.25 + 1024.0 * 120.0 / 60.0 / 48_000.0,
        "blocks chain sample-accurately",
    );

    // A host position snaps the running beat (a DAW seek moves the show).
    let snapped = ShowClock::from_transport_continuing(
        transport(true, Some(120.0), Some(40.0), Some(4), 48_000.0),
        120.0,
        next.beat,
    );
    assert_eq!(snapped.beat, 40.0, "host pos_beats snaps the running beat");
}

#[test]
fn beat_at_is_sample_accurate() {
    let mut clock = ShowClock::from_transport(
        transport(true, Some(120.0), Some(4.0), Some(4), 48_000.0),
        120.0,
    );
    let len = 512u32;
    // 120 bpm at 48 kHz is one beat per 24 000 samples.
    close(clock.beat_at(1), 4.0 + 1.0 / 24_000.0, "beat at sample 1");
    close(
        clock.beat_at(len - 1),
        4.0 + (len - 1) as f64 / 24_000.0,
        "beat at the last sample of the block",
    );
    let last = clock.beat_at(len - 1);
    let end = clock.beat_at(len);
    assert_eq!(
        end,
        clock.beat + len as f64 * 120.0 / 60.0 / 48_000.0,
        "beat_at(len) is the formula offset by the block length"
    );
    close(
        last,
        end - 1.0 / 24_000.0,
        "adjacent samples are one sample apart",
    );

    clock.advance(len);
    assert_eq!(
        clock.beat, end,
        "beat_at(len) equals the beat after advance(len)"
    );
}

#[test]
fn tempo_change_applies_next_block() {
    let view = transport(true, Some(120.0), Some(0.0), Some(4), 48_000.0);
    let mut first = ShowClock::from_transport(view, 120.0);
    // Inside a block the tempo is constant: the whole block uses the old bpm.
    close(
        first.beat_at(512),
        0.0 + 512.0 * 120.0 / 60.0 / 48_000.0,
        "the block uses its starting tempo",
    );
    first.advance(512);
    let after_first = first.beat;

    let mut second = ShowClock::from_transport_continuing(
        transport(true, Some(60.0), None, Some(4), 48_000.0),
        120.0,
        after_first,
    );
    assert_eq!(
        second.tempo_bpm, 60.0,
        "the new tempo lands at the next block"
    );
    assert_eq!(
        second.beat, after_first,
        "the beat is continuous across the change"
    );
    let mut at_old_tempo = ShowClock::from_transport_continuing(
        transport(true, Some(120.0), None, Some(4), 48_000.0),
        120.0,
        after_first,
    );
    second.advance(512);
    at_old_tempo.advance(512);
    close(
        second.beat,
        after_first + 512.0 * 60.0 / 60.0 / 48_000.0,
        "the next block advances at the new tempo",
    );
    assert!(
        second.beat < at_old_tempo.beat,
        "halving the tempo halves the beat advance"
    );
}

#[test]
fn not_playing_holds_the_beat() {
    let mut clock = ShowClock::from_transport(
        transport(false, Some(120.0), Some(8.0), Some(4), 48_000.0),
        120.0,
    );
    assert!(!clock.playing);
    clock.advance(512);
    assert_eq!(clock.beat, 8.0, "a stopped transport holds the beat");
    let mut more = ShowClock::from_transport_continuing(
        transport(false, Some(120.0), None, Some(4), 48_000.0),
        120.0,
        clock.beat,
    );
    more.advance(4096);
    assert_eq!(more.beat, 8.0, "free-run holds too while stopped");

    // Playing resumes from the held beat.
    let mut resumed = ShowClock::from_transport_continuing(
        transport(true, Some(120.0), None, Some(4), 48_000.0),
        120.0,
        8.0,
    );
    resumed.advance(512);
    close(
        resumed.beat,
        8.0 + 512.0 * 120.0 / 60.0 / 48_000.0,
        "the beat continues from where it held",
    );
}

#[test]
fn bad_tempo_or_sample_rate_falls_back() {
    for bad in [f64::NAN, 0.0, -1.0, 1e9, f64::INFINITY] {
        let clock = ShowClock::from_transport(
            transport(true, Some(bad), Some(1.0), Some(4), 48_000.0),
            96.0,
        );
        assert_eq!(
            clock.tempo_bpm, 96.0,
            "bad host tempo {bad} falls back to the show bpm"
        );
    }
    // A bad show bpm falls back to the default 120.
    let clock = ShowClock::from_transport(
        transport(true, None, Some(1.0), Some(4), 48_000.0),
        f64::NAN,
    );
    assert_eq!(clock.tempo_bpm, ShowClock::FALLBACK_BPM);
    assert_eq!(ShowClock::FALLBACK_BPM, 120.0);

    // Tempo boundaries are inclusive: 1 and 1000 are accepted, past them not.
    assert_eq!(
        ShowClock::from_transport(transport(true, Some(1.0), None, None, 48_000.0), 96.0).tempo_bpm,
        1.0
    );
    assert_eq!(
        ShowClock::from_transport(transport(true, Some(1000.0), None, None, 48_000.0), 96.0)
            .tempo_bpm,
        1000.0
    );
    assert_eq!(
        ShowClock::from_transport(transport(true, Some(1000.5), None, None, 48_000.0), 96.0)
            .tempo_bpm,
        96.0
    );

    for bad_rate in [f32::NAN, 0.0, -1.0, f32::INFINITY] {
        let clock = ShowClock::from_transport(
            transport(true, Some(120.0), Some(0.0), Some(4), bad_rate),
            120.0,
        );
        assert_eq!(
            clock.sample_rate,
            ShowClock::FALLBACK_SAMPLE_RATE,
            "bad sample rate {bad_rate} falls back to the fallback rate"
        );
        assert_eq!(clock.sample_rate, 48_000.0);
    }

    // A non-positive time-signature numerator is unknown → 4.
    for bad_sig in [Some(0), Some(-3)] {
        let clock = ShowClock::from_transport(
            transport(true, Some(120.0), Some(0.0), bad_sig, 48_000.0),
            120.0,
        );
        assert_eq!(clock.bar_beats, 4.0, "bad time signature {bad_sig:?} is 4");
    }

    // free_run sanitises its inputs too.
    let free = ShowClock::free_run(f64::NAN, -44100.0);
    assert!(free.playing);
    assert_eq!(free.tempo_bpm, ShowClock::FALLBACK_BPM);
    assert_eq!(free.sample_rate, ShowClock::FALLBACK_SAMPLE_RATE);
    assert_eq!(free.beat, 0.0);
    let free = ShowClock::free_run(90.0, 44_100.0);
    assert_eq!(free.tempo_bpm, 90.0);
    assert_eq!(free.sample_rate, 44_100.0);
}

#[test]
fn plugin_process_passes_through_with_clock_active() {
    let frames = 512;
    let left = test_signal(frames);
    let right: Vec<f32> = test_signal(frames).into_iter().rev().collect();
    let before_left = bits(&left);
    let before_right = bits(&right);

    let mut plugin = OwbShowPlug::default();
    let clock = plugin.clock();
    let mut left_buf = left.clone();
    let mut right_buf = right.clone();

    let pushed = {
        let mut channels: [&mut [f32]; 2] = [&mut left_buf, &mut right_buf];
        plugin.process_with_transport(
            &mut channels,
            transport(true, Some(150.0), Some(2.5), Some(4), 48_000.0),
        )
    };

    assert_eq!(pushed, frames * 2, "the clock rides alongside the ring tap");
    assert_eq!(
        bits(&left_buf),
        before_left,
        "left output must equal left input bit for bit with the clock active"
    );
    assert_eq!(
        bits(&right_buf),
        before_right,
        "right output must equal right input bit for bit with the clock active"
    );

    // The published clock is the block-start view.
    close(clock.beat(), 2.5, "published block-start beat");
    assert_eq!(clock.tempo_bpm(), 150.0);
    assert!(clock.playing());

    let mut popped = vec![0.0f32; frames * 2];
    assert_eq!(plugin.ring().pop_into(&mut popped), frames * 2);
    let expected: Vec<u32> = (0..frames)
        .flat_map(|i| [left_buf[i].to_bits(), right_buf[i].to_bits()])
        .collect();
    assert_eq!(
        bits(&popped),
        expected,
        "the ring still holds the same audio"
    );
}

#[test]
fn plugin_clock_free_runs_snaps_and_stops_the_tap() {
    let frames = 256;
    let mut plugin = OwbShowPlug::default();
    let clock = plugin.clock();

    let run_block = |plugin: &mut OwbShowPlug, view: TransportView| {
        let mut left = vec![0.25f32; frames];
        let mut right = vec![-0.25f32; frames];
        let before = bits(&left);
        let pushed = {
            let mut channels: [&mut [f32]; 2] = [&mut left, &mut right];
            plugin.process_with_transport(&mut channels, view)
        };
        assert_eq!(bits(&left), before, "audio stays bit-identical");
        pushed
    };

    // Block 1: no host position → free-run from 0.
    assert_eq!(
        run_block(
            &mut plugin,
            transport(true, Some(120.0), None, Some(4), 48_000.0)
        ),
        frames * 2
    );
    close(
        clock.beat(),
        0.0,
        "first free-running block starts at beat 0",
    );

    // Block 2: still no host position → starts where block 1 ended.
    assert_eq!(
        run_block(
            &mut plugin,
            transport(true, Some(120.0), None, Some(4), 48_000.0)
        ),
        frames * 2
    );
    let expected_second = frames as f64 * 120.0 / 60.0 / 48_000.0;
    close(
        clock.beat(),
        expected_second,
        "second block continues the beat",
    );

    // Block 3: host seek snaps the clock.
    assert_eq!(
        run_block(
            &mut plugin,
            transport(true, Some(120.0), Some(32.0), Some(4), 48_000.0)
        ),
        frames * 2
    );
    close(clock.beat(), 32.0, "host position snaps the running beat");

    // Block 4: stopped → the beat holds and the ring push stops, audio still untouched.
    let ring_before = plugin.ring().len();
    assert_eq!(
        run_block(
            &mut plugin,
            transport(false, Some(120.0), None, Some(4), 48_000.0)
        ),
        0,
        "a stopped transport pushes nothing to the ring"
    );
    assert_eq!(plugin.ring().len(), ring_before, "the ring did not grow");
    assert!(!clock.playing(), "published playing flag is false");
    close(
        clock.beat(),
        32.0 + frames as f64 * 120.0 / 60.0 / 48_000.0,
        "the stopped block holds the beat at the end of the last playing block",
    );
    assert_eq!(
        run_block(
            &mut plugin,
            transport(false, Some(120.0), None, Some(4), 48_000.0)
        ),
        0
    );
    close(
        clock.beat(),
        32.0 + frames as f64 * 120.0 / 60.0 / 48_000.0,
        "the beat keeps holding while stopped",
    );
}

#[test]
fn shared_clock_defaults_and_publishes() {
    let shared = SharedClock::new();
    assert!(!shared.playing());
    assert_eq!(shared.beat(), 0.0);
    assert_eq!(shared.tempo_bpm(), ShowClock::FALLBACK_BPM);

    let clock = ShowClock::from_transport(
        transport(true, Some(174.0), Some(9.25), Some(7), 44_100.0),
        120.0,
    );
    shared.publish(&clock);
    assert!(shared.playing());
    assert_eq!(shared.beat(), 9.25);
    assert_eq!(shared.tempo_bpm(), 174.0);

    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SharedClock>();
    assert_send_sync::<ShowClock>();
}

// --- show runtime in the plugin -------------------------------------------------

/// The repository's showcase `.owb`, compiled into the test binary so the fixture path is
/// independent of the working directory.
const SHOWCASE_OWB: &str = include_str!("../../../tests/data/showcase/showcase.owb");

/// A minimal two-scene `.owb` for the host-clock quantise tests: two oscillations (a, b),
/// scenes `intro`/`verse` on them, one 8-beat cue, no trigger rows.
const MINI_SHOW_OWB: &str = r#"{
  "format": "owb.project/1",
  "name": "host-show",
  "bpm": 120.0,
  "meter": [4, 4],
  "clock": "internal",
  "loop": false,
  "oscillations": [
    {
      "name": "a",
      "profile": "ideal-dc",
      "graph": {
        "nodes": [
          {"id": "src", "kind": "text", "params": [1.0], "text": "A"},
          {"id": "fit", "kind": "fit", "params": [0.08]},
          {"id": "scan", "kind": "scan", "params": [0.0, 0.0, 0.0, 1.0, 2.0]}
        ],
        "edges": [
          {"from": [0, 0], "to": [1, 0]},
          {"from": [1, 0], "to": [2, 0]}
        ]
      }
    },
    {
      "name": "b",
      "profile": "ideal-dc",
      "graph": {
        "nodes": [
          {"id": "src", "kind": "text", "params": [1.0], "text": "B"},
          {"id": "fit", "kind": "fit", "params": [0.08]},
          {"id": "scan", "kind": "scan", "params": [0.0, 0.0, 0.0, 1.0, 2.0]}
        ],
        "edges": [
          {"from": [0, 0], "to": [1, 0]},
          {"from": [1, 0], "to": [2, 0]}
        ]
      }
    }
  ],
  "scenes": [
    {"name": "intro", "oscillation": "a"},
    {"name": "verse", "oscillation": "b"}
  ],
  "cues": [
    {"oscillation": "a", "length_beats": 8.0, "transition": {"kind": "cut"}}
  ]
}"#;

/// A block-start clock at 120 bpm, 4/4, 48 kHz with the given host playing/beat state.
fn block_clock(playing: bool, beat: f64) -> ShowClock {
    ShowClock {
        playing,
        tempo_bpm: 120.0,
        beat,
        sample_rate: 48_000.0,
        bar_beats: 4.0,
    }
}

#[test]
fn load_owb_parses_a_fixture_and_rejects_garbage() {
    let mut host = ShowHost::new();
    assert!(!host.is_loaded());
    assert_eq!(host.owb_json(), None);

    host.load_owb(SHOWCASE_OWB)
        .expect("the showcase fixture parses and builds a host runtime");
    assert!(host.is_loaded());
    assert_eq!(
        host.owb_json(),
        Some(SHOWCASE_OWB),
        "the exact .owb text is kept for state save"
    );
    assert_eq!(
        host.current_scene(),
        None,
        "no scene has been requested yet"
    );

    let err = host
        .load_owb("{ this is not a .owb document")
        .expect_err("malformed JSON is rejected");
    assert!(!err.is_empty());
    assert!(host.is_loaded(), "a rejected load leaves the previous show");
    assert_eq!(host.owb_json(), Some(SHOWCASE_OWB));

    let err = host
        .load_owb("{}")
        .expect_err("valid JSON without the .owb format is rejected");
    assert!(err.contains("format") || err.contains("parse"), "{err}");
    assert_eq!(
        host.owb_json(),
        Some(SHOWCASE_OWB),
        "a rejected document leaves the previous show untouched"
    );
}

#[test]
fn state_round_trip() {
    let fixture = SHOWCASE_OWB;
    let params_a = ShowParams::default();
    let no_show = params_a.serialize_fields();
    assert_eq!(
        no_show.len(),
        HOST_PARAM_COUNT + 2,
        "no show loaded: the six show parameter values plus the tap and preview settings are persisted"
    );
    assert!(
        !no_show.contains_key(STATE_OWB_KEY),
        "no show loaded: no .owb text is persisted"
    );
    assert!(
        no_show.contains_key(STATE_TAP_KEY),
        "the tap settings are always persisted"
    );
    assert!(
        no_show.contains_key(STATE_PREVIEW_KEY),
        "the preview settings are always persisted"
    );
    for id in SHOW_PARAM_IDS {
        assert_eq!(
            no_show.get(id).map(String::as_str),
            Some("0"),
            "{id} default value is persisted"
        );
    }

    let mut with_show = no_show.clone();
    with_show.insert(STATE_OWB_KEY.to_string(), fixture.to_string());
    params_a
        .deserialize_state(&with_show)
        .expect("the fixture state loads");
    let fields = params_a.serialize_fields();
    assert_eq!(fields.len(), HOST_PARAM_COUNT + 3);
    assert_eq!(
        fields.get(STATE_OWB_KEY).map(String::as_str),
        Some(fixture),
        "serialize returns the exact .owb text"
    );
    assert_eq!(
        fields, with_show,
        "the .owb text, the param snapshot and the tap/preview settings survive a round trip"
    );

    let params_b = ShowParams::default();
    params_b.deserialize_fields(&fields);
    assert_eq!(
        params_b
            .serialize_fields()
            .get(STATE_OWB_KEY)
            .map(String::as_str),
        Some(fixture),
        "deserialize -> serialize is the same .owb text"
    );
    assert_eq!(
        params_b.serialize_fields(),
        fields,
        "deserialize -> serialize reproduces the persisted field map"
    );
    assert!(
        params_b.show().lock().expect("show host lock").is_loaded(),
        "the runtime was built from the restored state"
    );

    // Malformed state is rejected and leaves the previously loaded show in place.
    let mut bad = BTreeMap::new();
    bad.insert(STATE_OWB_KEY.to_string(), "{ broken .owb".to_string());
    let err = params_b
        .deserialize_state(&bad)
        .expect_err("malformed state is rejected");
    assert!(!err.is_empty());
    assert_eq!(
        params_b
            .serialize_fields()
            .get(STATE_OWB_KEY)
            .map(String::as_str),
        Some(fixture),
        "the previous show is untouched after a rejected load"
    );
    params_b.deserialize_fields(&bad);
    assert_eq!(
        params_b
            .serialize_fields()
            .get(STATE_OWB_KEY)
            .map(String::as_str),
        Some(fixture),
        "the trait hook rejects malformed state without replacing the show"
    );

    // A malformed parameter snapshot rejects the state before the show is touched.
    let mut bad_param = fields.clone();
    bad_param.insert("show.scene".to_string(), "not-an-int".to_string());
    let err = params_b
        .deserialize_state(&bad_param)
        .expect_err("a malformed parameter value is rejected");
    assert!(err.contains("show.scene"), "{err}");
    assert_eq!(
        params_b
            .serialize_fields()
            .get(STATE_OWB_KEY)
            .map(String::as_str),
        Some(fixture),
        "the previous show is untouched after a rejected parameter value"
    );
}

#[test]
fn feed_transport_with_no_show_is_a_noop() {
    let mut host = ShowHost::new();
    assert!(
        !host.feed_transport(&block_clock(true, 4.0)),
        "no .owb loaded: feed_transport changes nothing"
    );
    assert!(!host.feed_transport(&block_clock(false, 0.0)));
    assert!(!host.is_loaded());
    assert!(!host.is_playing());
    assert_eq!(host.current_scene(), None);
    assert_eq!(host.beat_now().expect("no runtime error"), None);
    assert!(
        host.request_scene("intro").is_err(),
        "a scene request without a show is rejected"
    );
}

#[test]
fn feed_transport_starts_and_stops_on_playing_edges() {
    let mut host = ShowHost::new();
    host.load_owb(MINI_SHOW_OWB).expect("the mini show loads");

    // The loaded runtime starts stopped at beat 0, matching this report: no change.
    assert!(
        !host.feed_transport(&block_clock(false, 0.0)),
        "stopped at beat 0 is the runtime's initial state"
    );
    assert!(!host.is_playing());
    assert_eq!(host.beat_now().expect("no error"), None);

    // Stopped -> playing: the play edge starts the runtime.
    assert!(
        host.feed_transport(&block_clock(true, 0.0)),
        "the play edge changes the runtime"
    );
    assert!(
        host.is_playing(),
        "the runtime was told the host is playing"
    );
    assert_eq!(host.beat_now().expect("no error"), Some(0.0));

    // Steady playing with a new host position: the runtime advances to it.
    assert!(
        host.feed_transport(&block_clock(true, 2.0)),
        "a new host position changes the runtime's transport"
    );
    assert!(host.is_playing());
    assert_eq!(host.beat_now().expect("no error"), Some(2.0));

    // Playing -> stopped: the pause edge stops the runtime.
    assert!(
        host.feed_transport(&block_clock(false, 2.0)),
        "the pause edge changes the runtime"
    );
    assert!(!host.is_playing(), "the runtime was told the host stopped");
    assert_eq!(host.beat_now().expect("no error"), None);
    assert!(
        !host.feed_transport(&block_clock(false, 2.0)),
        "a repeated stopped report changes nothing"
    );
}

#[test]
fn quantised_launch_waits_for_the_boundary() {
    let mut host = ShowHost::new();
    host.load_owb(MINI_SHOW_OWB).expect("the mini show loads");

    // Play from beat 0, then reach a mid-bar beat (bar is 4 beats at 4/4).
    assert!(host.feed_transport(&block_clock(true, 0.0)));
    host.feed_transport(&block_clock(true, 1.5));
    assert_eq!(host.current_scene(), None);

    // Request `intro` mid-bar: the scene default quantise is NextBar, so it waits.
    host.request_scene("intro").expect("intro is a scene");
    assert_eq!(host.current_scene(), None, "mid-bar: not launched yet");
    assert_eq!(host.requested_scene(), None);

    host.feed_transport(&block_clock(true, 3.9));
    assert_eq!(
        host.current_scene(),
        None,
        "beat 3.9 is before the bar line"
    );
    assert_eq!(host.requested_scene(), None);

    host.feed_transport(&block_clock(true, 4.0));
    assert_eq!(
        host.current_scene(),
        Some("intro"),
        "landed on the bar line"
    );
    assert_eq!(host.requested_scene(), Some("intro"));

    // A second request at beat 5.0 waits for the next bar (beat 8.0).
    host.feed_transport(&block_clock(true, 5.0));
    host.request_scene("verse").expect("verse is a scene");
    host.feed_transport(&block_clock(true, 7.9));
    assert_eq!(host.current_scene(), Some("intro"), "not before beat 8");
    host.feed_transport(&block_clock(true, 8.0));
    // The request lands on the bar line: `requested_scene` flips here. `current_scene`
    // takes over when the one-sample switch window is consumed by a rendered frame (the
    // frame path lands in /S7), so it is still the outgoing scene at this point.
    assert_eq!(
        host.requested_scene(),
        Some("verse"),
        "the launch landed on the bar line"
    );
    assert_eq!(
        host.current_scene(),
        Some("intro"),
        "the current scene waits for the frame path to consume the switch window"
    );

    // Unknown scenes are rejected without disturbing the current scene.
    assert!(host.request_scene("ghost").is_err());
    assert_eq!(host.current_scene(), Some("intro"));
    assert_eq!(host.requested_scene(), Some("verse"));
}

#[test]
fn pass_through_stays_bitwise_identical_with_a_show_loaded() {
    let frames = 512;
    let left = test_signal(frames);
    let right: Vec<f32> = test_signal(frames).into_iter().rev().collect();
    let before_left = bits(&left);
    let before_right = bits(&right);

    let mut plugin = OwbShowPlug::default();
    plugin
        .load_owb(SHOWCASE_OWB)
        .expect("the show loads into the plugin");
    let show = plugin.show();
    let mut left_buf = left.clone();
    let mut right_buf = right.clone();

    let pushed = {
        let mut channels: [&mut [f32]; 2] = [&mut left_buf, &mut right_buf];
        plugin.process_with_transport(
            &mut channels,
            transport(true, Some(128.0), Some(4.0), Some(4), 48_000.0),
        )
    };

    assert_eq!(pushed, frames * 2, "the ring tap is unchanged by the show");
    assert_eq!(
        bits(&left_buf),
        before_left,
        "left output must equal left input bit for bit with a show loaded"
    );
    assert_eq!(
        bits(&right_buf),
        before_right,
        "right output must equal right input bit for bit with a show loaded"
    );
    {
        let host = show.lock().expect("show host lock");
        assert!(host.is_loaded());
        assert!(
            host.is_playing(),
            "the block's transport reached the show runtime"
        );
    }

    let mut popped = vec![0.0f32; frames * 2];
    assert_eq!(plugin.ring().pop_into(&mut popped), frames * 2);
    let expected: Vec<u32> = (0..frames)
        .flat_map(|i| [left_buf[i].to_bits(), right_buf[i].to_bits()])
        .collect();
    assert_eq!(
        bits(&popped),
        expected,
        "the ring still holds the same stereo audio"
    );
}

// --- MIDI trigger rows and the OSC door -----------------------------------------

/// A two-scene, two-cue inline `.owb` with trigger rows for note 60 launches
/// `intro`, CC 21 launches `verse`, and the OSC address `/owb/trigger/verse` launches
/// `verse`. All rows use the trigger table defaults (`scene` -> `NextBar`).
const TRIGGER_SHOW_OWB: &str = r#"{
  "format": "owb.project/1",
  "name": "trigger-show",
  "bpm": 120.0,
  "meter": [4, 4],
  "clock": "internal",
  "loop": false,
  "oscillations": [
    {
      "name": "a",
      "profile": "ideal-dc",
      "graph": {
        "nodes": [
          {"id": "src", "kind": "text", "params": [1.0], "text": "A"},
          {"id": "fit", "kind": "fit", "params": [0.08]},
          {"id": "scan", "kind": "scan", "params": [0.0, 0.0, 0.0, 1.0, 2.0]}
        ],
        "edges": [
          {"from": [0, 0], "to": [1, 0]},
          {"from": [1, 0], "to": [2, 0]}
        ]
      }
    },
    {
      "name": "b",
      "profile": "ideal-dc",
      "graph": {
        "nodes": [
          {"id": "src", "kind": "text", "params": [1.0], "text": "B"},
          {"id": "fit", "kind": "fit", "params": [0.08]},
          {"id": "scan", "kind": "scan", "params": [0.0, 0.0, 0.0, 1.0, 2.0]}
        ],
        "edges": [
          {"from": [0, 0], "to": [1, 0]},
          {"from": [1, 0], "to": [2, 0]}
        ]
      }
    }
  ],
  "scenes": [
    {"name": "intro", "oscillation": "a"},
    {"name": "verse", "oscillation": "b"}
  ],
  "cues": [
    {"oscillation": "a", "length_beats": 8.0, "transition": {"kind": "cut"}},
    {"oscillation": "b", "length_beats": 8.0, "transition": {"kind": "cut"}}
  ],
  "triggers": [
    {"on": {"note": 60}, "action": "scene", "scene": "intro"},
    {"on": {"cc": 21}, "action": "scene", "scene": "verse"},
    {"on": {"osc": "/owb/trigger/verse"}, "action": "scene", "scene": "verse"}
  ]
}"#;

fn trigger_show_host() -> ShowHost {
    let mut host = ShowHost::new();
    host.load_owb(TRIGGER_SHOW_OWB)
        .expect("the trigger fixture loads");
    host
}

fn note_on(note: u8, velocity: u8) -> MidiMsg {
    MidiMsg::NoteOn {
        channel: 0,
        note,
        velocity,
    }
}

fn control_change(cc: u8, value: u8) -> MidiMsg {
    MidiMsg::ControlChange {
        channel: 0,
        cc,
        value,
    }
}

fn osc(address: &str) -> OscMessage {
    OscMessage {
        address: address.to_string(),
        args: Vec::new(),
    }
}

#[test]
fn midi_note_trigger_row_launches_its_scene() {
    let mut host = trigger_show_host();

    // Host playing mid-bar (bar is 4 beats at 4/4); no scene yet.
    assert!(host.feed_transport(&block_clock(true, 1.0)));
    assert_eq!(host.current_scene(), None);

    // The note row fires: the control log grows (handle_midi reports the change), and the
    // scene default quantise (`NextBar`) waits for beat 4.0.
    assert!(
        host.handle_midi(&note_on(60, 100), 0.0),
        "the note 60 row accepted the trigger"
    );
    assert_eq!(
        host.requested_scene(),
        None,
        "NextBar waits for the bar line"
    );
    assert_eq!(host.current_scene(), None);

    host.feed_transport(&block_clock(true, 3.9));
    assert_eq!(
        host.current_scene(),
        None,
        "beat 3.9 is before the bar line"
    );

    host.feed_transport(&block_clock(true, 4.0));
    assert_eq!(
        host.requested_scene(),
        Some("intro"),
        "the row's scene landed on the bar line"
    );
    assert_eq!(host.current_scene(), Some("intro"));

    // A note-off for the scene row is not a held momentary write: it changes nothing.
    assert!(!host.handle_midi(
        &MidiMsg::NoteOff {
            channel: 0,
            note: 60,
            velocity: 0,
        },
        0.0
    ));
    assert_eq!(host.current_scene(), Some("intro"));
}

#[test]
fn midi_cc_trigger_row_launches_its_scene() {
    let mut host = trigger_show_host();
    assert!(host.feed_transport(&block_clock(true, 1.0)));

    assert!(
        host.handle_midi(&control_change(21, 127), 0.0),
        "the CC 21 row accepted the trigger"
    );
    assert_eq!(host.requested_scene(), None);

    host.feed_transport(&block_clock(true, 3.9));
    assert_eq!(host.current_scene(), None, "not before the bar line");

    host.feed_transport(&block_clock(true, 4.0));
    assert_eq!(host.requested_scene(), Some("verse"));
    assert_eq!(host.current_scene(), Some("verse"));
}

#[test]
fn midi_note_with_no_row_changes_nothing() {
    let mut host = trigger_show_host();
    assert!(host.feed_transport(&block_clock(true, 1.0)));

    assert!(
        !host.handle_midi(&note_on(61, 100), 0.0),
        "an unbound note changes nothing"
    );
    assert!(
        !host.handle_midi(&control_change(22, 127), 0.0),
        "an unbound CC changes nothing"
    );
    assert_eq!(host.requested_scene(), None);
    assert_eq!(host.current_scene(), None);

    // The notes/CCs did not arm anything: the bar line still launches no scene.
    host.feed_transport(&block_clock(true, 4.0));
    assert_eq!(host.current_scene(), None);

    // No `.owb` loaded: both input doors are no-ops.
    let mut empty = ShowHost::new();
    assert!(!empty.handle_midi(&note_on(60, 100), 0.0));
    assert!(!empty.handle_osc(&osc("/owb/session/next"), 0.0));
}

#[test]
fn osc_session_next_advances_at_the_bar_line() {
    let mut host = trigger_show_host();
    assert!(host.feed_transport(&block_clock(true, 1.0)));

    assert!(
        host.handle_osc(&osc("/owb/session/next"), 0.0),
        "the built-in session verb is accepted"
    );
    // NextBar quantises the cue jump: the rendered beat is still 1.0 until beat 4.
    assert_eq!(host.beat_now().expect("no error"), Some(1.0));

    host.feed_transport(&block_clock(true, 3.9));
    assert_eq!(host.beat_now().expect("no error"), Some(3.9));

    // At beat 4.0 the `next` action lands and moves the playhead to cue 1 (beat 8.0).
    host.feed_transport(&block_clock(true, 4.0));
    assert_eq!(
        host.beat_now().expect("no error"),
        Some(8.0),
        "cue 1 starts at beat 8.0"
    );
}

#[test]
fn osc_trigger_row_fires_and_wrong_address_is_rejected() {
    let mut host = trigger_show_host();
    assert!(host.feed_transport(&block_clock(true, 1.0)));

    assert!(
        !host.handle_osc(&osc("/owb/not-a-command"), 0.0),
        "an unknown address is rejected"
    );
    assert_eq!(host.current_scene(), None);

    assert!(
        host.handle_osc(&osc("/owb/trigger/verse"), 0.0),
        "the OSC trigger row accepted the message"
    );
    assert_eq!(host.requested_scene(), None, "NextBar waits for the bar");

    host.feed_transport(&block_clock(true, 4.0));
    assert_eq!(host.requested_scene(), Some("verse"));
    assert_eq!(host.current_scene(), Some("verse"));
}

#[test]
fn host_midi_value_scaling_maps_unit_range_to_0_127() {
    // The u8 scaling at 0, 0.5 and 1.0 (0.5 * 127 = 63.5 -> 64, round-half-away-from-zero).
    assert_eq!(unit_to_midi_u7(0.0), 0);
    assert_eq!(unit_to_midi_u7(0.5), 64);
    assert_eq!(unit_to_midi_u7(1.0), 127);
    // Out-of-range and non-finite values clamp, never panic.
    assert_eq!(unit_to_midi_u7(-1.0), 0);
    assert_eq!(unit_to_midi_u7(2.0), 127);
    assert_eq!(unit_to_midi_u7(f32::NAN), 0);

    assert_eq!(host_note_on(60, 0.0), note_on(60, 0));
    assert_eq!(host_note_on(60, 0.5), note_on(60, 64));
    assert_eq!(host_note_on(60, 1.0), note_on(60, 127));
    assert_eq!(
        host_note_off(60),
        MidiMsg::NoteOff {
            channel: 0,
            note: 60,
            velocity: 0,
        }
    );
    assert_eq!(host_control_change(21, 0.0), control_change(21, 0));
    assert_eq!(host_control_change(21, 0.5), control_change(21, 64));
    assert_eq!(host_control_change(21, 1.0), control_change(21, 127));
}

// --- tap settings in plugin state ------------------------------------------------

/// Golden text of the default [`TapState`] serialized by `serde_json`, fields in declared
/// order (without `sample_rate`, which is source-derived and not stored).
const DEFAULT_TAP_STATE_JSON: &str = r#"{"frame_rate":60.0,"band_edges_hz":[0.0,300.0,1500.0,20000.0],"onset_ratio":1.8,"tempo_min_bpm":60.0,"tempo_max_bpm":180.0,"window_frames":64}"#;

/// A valid non-default tap state for round-trip tests.
fn non_default_tap_state() -> TapState {
    TapState {
        frame_rate: 30.0,
        band_edges_hz: [0.0, 200.0, 2_000.0, 16_000.0],
        onset_ratio: 2.5,
        tempo_min_bpm: 50.0,
        tempo_max_bpm: 200.0,
        window_frames: 128,
    }
}

#[test]
fn tap_state_defaults_when_absent_from_state() {
    let params = ShowParams::default();
    assert_eq!(
        params.tap_state(),
        TapState::default(),
        "a fresh plugin starts with the default tap settings"
    );
    let defaults = params.tap_state();
    assert_eq!(defaults.frame_rate, 60.0);
    assert_eq!(defaults.band_edges_hz, [0.0, 300.0, 1_500.0, 20_000.0]);
    assert_eq!(defaults.onset_ratio, 1.8);
    assert_eq!(defaults.tempo_min_bpm, 60.0);
    assert_eq!(defaults.tempo_max_bpm, 180.0);
    assert_eq!(defaults.window_frames, 64);
    assert_eq!(
        defaults.validate(),
        Ok(()),
        "the default tap settings are valid"
    );

    // A legacy state (six param values only: no "tap", no "owb") loads and resets any
    // non-default tap settings to the defaults.
    let mut params = ShowParams::default();
    params
        .set_tap_state(non_default_tap_state())
        .expect("the non-default tap state is valid");
    let mut legacy = BTreeMap::new();
    for id in SHOW_PARAM_IDS {
        legacy.insert(id.to_string(), "0".to_string());
    }
    assert!(!legacy.contains_key(STATE_TAP_KEY));
    params
        .deserialize_state(&legacy)
        .expect("a legacy state without a tap field still loads");
    assert_eq!(
        params.tap_state(),
        TapState::default(),
        "a missing tap field loads the defaults"
    );

    // A partial tap object fills the omitted fields from the defaults (serde(default)).
    let mut partial = legacy.clone();
    partial.insert(
        STATE_TAP_KEY.to_string(),
        r#"{"onset_ratio":2.5}"#.to_string(),
    );
    params
        .deserialize_state(&partial)
        .expect("a partial tap object loads with defaults for the missing fields");
    assert_eq!(
        params.tap_state(),
        TapState {
            onset_ratio: 2.5,
            ..TapState::default()
        }
    );
}

#[test]
fn tap_state_round_trips_through_state_fields() {
    let mut params = ShowParams::default();
    let custom = non_default_tap_state();
    params
        .set_tap_state(custom)
        .expect("the non-default tap state is valid");
    assert_eq!(params.tap_state(), custom);

    let fields = params.serialize_fields();
    let restored = ShowParams::default();
    assert_eq!(
        restored.tap_state(),
        TapState::default(),
        "the restored plugin starts from defaults"
    );
    restored.deserialize_fields(&fields);
    assert_eq!(
        restored.tap_state(),
        custom,
        "set -> save -> restore returns the same tap settings"
    );
    assert_eq!(
        restored.serialize_fields().get(STATE_TAP_KEY),
        fields.get(STATE_TAP_KEY),
        "deserialize -> serialize reproduces the exact tap JSON"
    );

    // Fallible restore agrees with the trait hook.
    let restored_again = ShowParams::default();
    restored_again
        .deserialize_state(&fields)
        .expect("the saved state is accepted");
    assert_eq!(restored_again.tap_state(), custom);

    // Invalid settings are rejected by the setter and leave the previous state untouched.
    let mut params = ShowParams::default();
    for bad in [
        TapState {
            frame_rate: 0.0,
            ..TapState::default()
        },
        TapState {
            band_edges_hz: [0.0, 300.0, 300.0, 20_000.0],
            ..TapState::default()
        },
        TapState {
            onset_ratio: -1.0,
            ..TapState::default()
        },
        TapState {
            tempo_min_bpm: 0.0,
            ..TapState::default()
        },
        TapState {
            tempo_min_bpm: 200.0,
            tempo_max_bpm: 100.0,
            ..TapState::default()
        },
        TapState {
            window_frames: 0,
            ..TapState::default()
        },
        TapState {
            frame_rate: f64::NAN,
            ..TapState::default()
        },
    ] {
        assert!(
            bad.validate().is_err(),
            "invalid tap state must fail validation: {bad:?}"
        );
        assert!(
            params.set_tap_state(bad).is_err(),
            "set_tap_state rejects invalid settings: {bad:?}"
        );
        assert_eq!(
            params.tap_state(),
            TapState::default(),
            "a rejected setter call leaves the previous tap state untouched"
        );
    }
}

#[test]
fn malformed_tap_state_rejects_the_whole_state() {
    let mut params = ShowParams::default();
    params
        .set_tap_state(non_default_tap_state())
        .expect("the non-default tap state is valid");
    let mut base = BTreeMap::new();
    base.insert(STATE_OWB_KEY.to_string(), SHOWCASE_OWB.to_string());
    for id in SHOW_PARAM_IDS {
        base.insert(id.to_string(), "0".to_string());
    }
    // The loaded state is authoritative: absent "tap" would default the tap settings, so
    // the baseline state carries the custom tap state explicitly.
    base.insert(
        STATE_TAP_KEY.to_string(),
        r#"{"frame_rate":30.0,"band_edges_hz":[0.0,200.0,2000.0,16000.0],"onset_ratio":2.5,"tempo_min_bpm":50.0,"tempo_max_bpm":200.0,"window_frames":128}"#.to_string(),
    );
    params
        .deserialize_state(&base)
        .expect("the showcase show loads");
    let baseline = params.serialize_fields();
    assert_eq!(
        baseline.get(STATE_TAP_KEY).map(String::as_str),
        Some(
            r#"{"frame_rate":30.0,"band_edges_hz":[0.0,200.0,2000.0,16000.0],"onset_ratio":2.5,"tempo_min_bpm":50.0,"tempo_max_bpm":200.0,"window_frames":128}"#
        ),
        "the baseline carries the custom tap state"
    );

    let malformed_tap = [
        ("garbage JSON", "{ this is not json"),
        ("unknown key", r#"{"frame_rate":60.0,"unknown":1}"#),
        (
            "bad band edge ordering",
            r#"{"band_edges_hz":[0.0,1500.0,300.0,20000.0]}"#,
        ),
        ("null window_frames", r#"{"window_frames":null}"#),
        ("zero frame_rate", r#"{"frame_rate":0.0}"#),
        (
            "inverted tempo range",
            r#"{"tempo_min_bpm":200.0,"tempo_max_bpm":60.0}"#,
        ),
    ];
    for (label, tap_json) in malformed_tap {
        let mut bad = baseline.clone();
        bad.insert(STATE_TAP_KEY.to_string(), tap_json.to_string());
        // Also change the parameter snapshot: none of the state may be half-applied.
        bad.insert("show.scene".to_string(), "5".to_string());

        let err = params
            .deserialize_state(&bad)
            .expect_err(&format!("{label}: the state is rejected"));
        assert!(!err.is_empty(), "{label}: the error is described");
        assert_eq!(
            params.serialize_fields(),
            baseline,
            "{label}: deserialize_state leaves the show and tap state untouched"
        );

        params.deserialize_fields(&bad);
        assert_eq!(
            params.serialize_fields(),
            baseline,
            "{label}: the trait hook leaves the show and tap state untouched"
        );
    }
}

#[test]
fn tap_state_golden_json() {
    let params = ShowParams::default();
    let fields = params.serialize_fields();
    assert_eq!(
        fields.get(STATE_TAP_KEY).map(String::as_str),
        Some(DEFAULT_TAP_STATE_JSON),
        "the default TapState text is pinned in declared field order"
    );
    assert_eq!(
        serde_json::to_string(&TapState::default()).expect("the default tap state serialises"),
        DEFAULT_TAP_STATE_JSON
    );
    let parsed: TapState =
        serde_json::from_str(DEFAULT_TAP_STATE_JSON).expect("the golden text deserialises");
    assert_eq!(parsed, TapState::default());
}

#[test]
fn state_serialization_is_deterministic() {
    let mut params = ShowParams::default();
    params
        .set_tap_state(non_default_tap_state())
        .expect("the non-default tap state is valid");
    let mut seeded = BTreeMap::new();
    seeded.insert(STATE_OWB_KEY.to_string(), MINI_SHOW_OWB.to_string());
    for id in SHOW_PARAM_IDS {
        seeded.insert(id.to_string(), "0".to_string());
    }
    params
        .deserialize_state(&seeded)
        .expect("the mini show loads");

    let first = params.serialize_fields();
    let restored = ShowParams::default();
    restored
        .deserialize_state(&first)
        .expect("the serialized state loads");
    let second = restored.serialize_fields();
    let third = restored.serialize_fields();

    assert_eq!(
        first, second,
        "serialize -> deserialize -> serialize is stable"
    );
    assert_eq!(second, third, "repeated serialization is deterministic");
    assert_eq!(
        first.get(STATE_TAP_KEY),
        second.get(STATE_TAP_KEY),
        "the tap JSON text is byte-identical across a round trip"
    );
}

// --- ring → TapConsumer → owb-react tap / bridge --------------------------------

/// A stereo interleaved click train at `rate` Hz: `clicks` bursts starting at sample `first`,
/// `interval` samples apart; each burst is 720 samples of a 2 kHz tone with a 4 ms decay at
/// amplitude 0.9 (the s6-01/s6-05 click shape), identical on both channels.
fn click_train(rate: u32, frames: usize, first: usize, interval: usize, clicks: usize) -> Vec<f32> {
    let mut mono = vec![0.0f32; frames];
    for k in 0..clicks {
        let start = first + k * interval;
        for i in 0..720 {
            let at = start + i;
            if at >= frames {
                break;
            }
            let t = i as f64 / rate as f64;
            let value = 0.9 * (-t / 0.004).exp() * (std::f64::consts::TAU * 2_000.0 * t).sin();
            mono[at] = value as f32;
        }
    }
    let mut interleaved = Vec::with_capacity(frames * 2);
    for sample in &mono {
        interleaved.push(*sample);
        interleaved.push(*sample);
    }
    interleaved
}

/// Minimal stereo 32-bit IEEE-float WAV: the exact `f32` bits of `interleaved` round-trip
/// through `owb_react::read_wav` without quantisation.
fn stereo_f32_wav(sample_rate: u32, interleaved: &[f32]) -> Vec<u8> {
    let data_len = (interleaved.len() * 4) as u32;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&3u16.to_le_bytes()); // format tag 3: IEEE float
    wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2 * 4).to_le_bytes());
    wav.extend_from_slice(&8u16.to_le_bytes());
    wav.extend_from_slice(&32u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for sample in interleaved {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

#[test]
fn ring_drained_through_tap_consumer_matches_replay_of_the_same_pcm() {
    let rate = 48_000u32;
    let frames = 96_000usize; // 2 s at 48 kHz = 120 tap frames at 60 fps
    let pcm = click_train(rate, frames, 4_000, 24_000, 4);

    // Push the stereo pair into the ring the way `process_block` / `tap` does.
    let left: Vec<f32> = pcm.iter().step_by(2).copied().collect();
    let right: Vec<f32> = pcm.iter().skip(1).step_by(2).copied().collect();
    let ring = Ring::new(1 << 18); // 262 144 samples >= frames * 2
    assert_eq!(ring.push_interleaved(&left, &right), pcm.len());
    assert_eq!(ring.drops(), 0);

    let mut consumer = TapConsumer::new(rate as f64, TapSettings::default());
    let mut drained: Vec<TapFrame> = Vec::new();
    let count = consumer.drain(&ring, &mut drained);
    assert_eq!(count, drained.len());
    assert_eq!(count, 120, "2 s at 48 kHz / 60 fps = 120 tap frames");
    assert!(ring.is_empty(), "drain consumes every queued sample");

    // The CLI `--tap` replay: the same PCM in a WAV through `owb_react::replay_wav`.
    let wav = stereo_f32_wav(rate, &pcm);
    let replay = owb_react::replay_wav(&wav, TapSettings::default())
        .expect("the float WAV reader accepts the fixture");
    assert_eq!(
        drained, replay,
        "ring -> TapConsumer is the identical frame stream as replay_wav \
         (index/level/peak/low/mid/high/flux/onset/tempo_bpm/phase_01)"
    );

    let onsets: Vec<u64> = drained
        .iter()
        .filter(|frame| frame.onset)
        .map(|frame| frame.index)
        .collect();
    assert_eq!(
        onsets.first(),
        Some(&5),
        "the first click at sample 4000 is frame 5"
    );
    assert!(
        onsets.len() >= 3,
        "the click train drives the tempo estimate: {onsets:?}"
    );
    let tempo = drained
        .last()
        .and_then(|frame| frame.tempo_bpm)
        .expect("tempo after three onsets");
    assert!(
        (tempo - 120.0).abs() < 1e-6,
        "clicks every 0.5 s are 120 bpm, got {tempo}"
    );
}

#[test]
fn drain_is_independent_of_ring_push_chunking() {
    let pcm = click_train(48_000, 96_000, 4_000, 24_000, 4);

    let collect = |block: Option<usize>| -> Vec<TapFrame> {
        let ring = Ring::new(1 << 18);
        let mut consumer = TapConsumer::new(48_000.0, TapSettings::default());
        let mut frames = Vec::new();
        match block {
            None => {
                assert_eq!(ring.push_slice(&pcm), pcm.len());
                consumer.drain(&ring, &mut frames);
            }
            Some(size) => {
                for chunk in pcm.chunks(size) {
                    assert_eq!(ring.push_slice(chunk), chunk.len());
                    consumer.drain(&ring, &mut frames);
                }
            }
        }
        assert!(ring.is_empty());
        frames
    };

    let one_block = collect(None);
    let blocks_32 = collect(Some(32));
    let blocks_96 = collect(Some(96));
    assert_eq!(one_block.len(), 120);
    assert_eq!(
        blocks_32, one_block,
        "pushing 32-sample blocks changes no frame"
    );
    assert_eq!(
        blocks_96, one_block,
        "pushing 96-sample blocks changes no frame"
    );
}

#[test]
fn empty_ring_drains_zero_frames() {
    let ring = Ring::new(1600);
    let mut consumer = TapConsumer::new(48_000.0, TapSettings::default());
    let mut frames = Vec::new();
    assert_eq!(consumer.drain(&ring, &mut frames), 0);
    assert!(frames.is_empty(), "an empty ring appends no frame");
    assert_eq!(consumer.tap().sample_rate(), 48_000.0);
    assert_eq!(consumer.tap().samples_per_frame(), 800);

    let default_ring = Ring::default();
    assert_eq!(consumer.drain(&default_ring, &mut frames), 0);
    assert!(frames.is_empty());
}

#[test]
fn lone_ring_sample_is_cleared_not_carried() {
    let ring = Ring::new(2048);
    let mut consumer = TapConsumer::new(48_000.0, TapSettings::default());
    assert_eq!(ring.push_slice(&[0.5]), 1);
    let mut frames = Vec::new();
    assert_eq!(
        consumer.drain(&ring, &mut frames),
        0,
        "a lone sample cannot make a stereo frame"
    );
    assert!(ring.is_empty(), "the lone sample was popped and cleared");

    // 800 silent stereo frames after the lone sample: had it been carried, the first frame
    // would start with 0.5 and report a non-zero level.
    let silence = vec![0.0f32; 800 * 2];
    assert_eq!(ring.push_slice(&silence), 800 * 2);
    assert_eq!(consumer.drain(&ring, &mut frames), 1);
    assert_eq!(frames[0].level, 0.0);
}

#[test]
fn events_from_drained_frames_match_the_bridge() {
    let pcm = click_train(48_000, 48_000, 4_000, 12_000, 3);
    let ring = Ring::new(1 << 18);
    assert_eq!(ring.push_slice(&pcm), pcm.len());
    let mut consumer = TapConsumer::new(48_000.0, TapSettings::default());
    let mut frames = Vec::new();
    assert_eq!(consumer.drain(&ring, &mut frames), 60);
    assert!(!frames.is_empty());

    let mut events: Vec<AudioEvent> = Vec::new();
    consumer.events(&frames, &mut events);

    let mut bridge = AudioBridge::new(BridgeSettings::default());
    let mut want: Vec<AudioEvent> = Vec::new();
    for frame in &frames {
        want.extend(bridge.events(frame));
    }
    assert_eq!(
        events, want,
        "TapConsumer::events is the direct AudioBridge path"
    );
    assert_eq!(events.len(), frames.len() * 5, "five events per frame");
    assert_eq!(events[0].kind, AudioKind::Onset, "frame order: onset first");
    for (index, event) in events.iter().enumerate() {
        assert!(
            event.value.is_finite(),
            "event {index} value must be finite: {}",
            event.value
        );
    }
}

#[test]
fn ring_drops_do_not_panic_or_change_frame_shape() {
    // 1600 rounds to 2048 samples = 1024 stereo frames: one full analysis frame + partial.
    let ring = Ring::new(1600);
    let mut pcm = Vec::with_capacity(4_800 * 2);
    for i in 0..4_800 {
        let t = i as f64 / 48_000.0;
        let value = (2.0 * (std::f64::consts::TAU * 440.0 * t).sin()) as f32;
        pcm.push(value);
        pcm.push(value);
    }
    let pushed = ring.push_slice(&pcm);
    assert_eq!(pushed, 2048, "the ring fills to its power-of-two capacity");
    assert_eq!(
        ring.drops(),
        (pcm.len() - pushed) as u64,
        "the samples that did not fit are counted"
    );
    assert!(
        ring.drops() > 0,
        "the fixture must actually overflow the ring"
    );

    let mut consumer = TapConsumer::new(48_000.0, TapSettings::default());
    let mut frames = Vec::new();
    let count = consumer.drain(&ring, &mut frames);
    assert_eq!(count, frames.len());
    assert!(ring.is_empty(), "drain empties what the ring kept");
    assert_eq!(count, 1, "1024 stereo frames hold one 800-sample tap frame");

    for (index, frame) in frames.iter().enumerate() {
        assert_eq!(frame.index, index as u64);
        for (name, value, max) in [
            ("level", frame.level, 1.0),
            ("peak", frame.peak, 1.0),
            ("low", frame.low, 1.0),
            ("mid", frame.mid, 1.0),
            ("high", frame.high, 1.0),
            ("flux", frame.flux, 3.0),
            ("phase_01", frame.phase_01, 1.0),
        ] {
            assert!(
                value.is_finite(),
                "ring drops: {name} must stay finite, got {value}"
            );
            assert!(
                (0.0..=max).contains(&value),
                "ring drops: {name} = {value} left 0..={max}"
            );
        }
        if let Some(bpm) = frame.tempo_bpm {
            assert!(
                bpm.is_finite() && bpm > 0.0,
                "tempo_bpm must be usable: {bpm}"
            );
        }
    }
}

#[test]
fn plugin_tap_consumer_uses_the_plugin_sample_rate() {
    let plugin = OwbShowPlug::default();
    let consumer = plugin.tap_consumer(TapSettings::default());
    assert_eq!(consumer.tap().sample_rate(), 48_000.0);
    assert_eq!(consumer.tap().samples_per_frame(), 800);

    let mut slow_settings = TapSettings::default();
    slow_settings.frame_rate = 30.0;
    let slow = plugin.tap_consumer(slow_settings);
    assert_eq!(slow.tap().sample_rate(), 48_000.0);
    assert_eq!(slow.tap().samples_per_frame(), 1_600);
}

// --- real-time loopback (audio callback vs visuals) -----------------------------

/// Blocks driven by the loopback audio side (4000 × 512 frames ≈ 42.7 s at 48 kHz).
const RT_LOOPBACK_BLOCKS: usize = 4_000;

/// Stereo frames per audio block (512 samples per channel, the audio-callback body's block).
const RT_LOOPBACK_FRAMES: usize = 512;

/// The heaviest bundled showcase `.owb`: the only `tests/data/showcase/` fixture, with 9
/// oscillations/cues, all transition kinds and six trigger rows.
const RT_LOOPBACK_SHOW: &str = "showcase.owb";

/// Deterministic finite stereo block for the loopback: two tones per channel plus awkward
/// finite bit patterns (signed zero, smallest subnormals) for the bit-identity check.
fn rt_audio_block(frames: usize) -> (Vec<f32>, Vec<f32>) {
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    for i in 0..frames {
        let t = i as f64 / 48_000.0;
        let l = (0.6 * (std::f64::consts::TAU * 440.0 * t).sin()
            + 0.2 * (std::f64::consts::TAU * 1_320.0 * t).sin()) as f32;
        let r = (0.5 * (std::f64::consts::TAU * 660.0 * t).sin()
            + 0.15 * (std::f64::consts::TAU * 1_760.0 * t).cos()) as f32;
        left.push(l);
        right.push(r);
    }
    if frames > 0 {
        left[0] = -0.0;
        right[0] = 0.0;
    }
    if frames > 1 {
        left[1] = f32::from_bits(0x0000_0001);
        right[1] = f32::from_bits(0x8000_0001);
    }
    (left, right)
}

fn f32_bits_equal(actual: &[f32], expected: &[f32]) -> bool {
    actual.len() == expected.len()
        && actual
            .iter()
            .zip(expected.iter())
            .all(|(a, b)| a.to_bits() == b.to_bits())
}

#[derive(Default)]
struct VisualCounts {
    iterations: u64,
    frames: u64,
}

struct RtLoopbackStats {
    blocks: usize,
    samples: usize,
    min_us: u32,
    mean_us: f64,
    p95_us: u32,
    max_us: u32,
    show: &'static str,
    visual_iters: u64,
    visual_frames: u64,
    drops: u64,
    pushed: u64,
    requested: u64,
    wall_ms: f64,
}

fn rt_loopback_json(stats: &RtLoopbackStats) -> String {
    format!(
        "{{\"blocks\":{},\"samples\":{},\"min_us\":{},\"mean_us\":{:.3},\"p95_us\":{},\
         \"max_us\":{},\"show\":\"{}\",\"visual_iters\":{},\"visual_frames\":{},\"drops\":{}}}",
        stats.blocks,
        stats.samples,
        stats.min_us,
        stats.mean_us,
        stats.p95_us,
        stats.max_us,
        stats.show,
        stats.visual_iters,
        stats.visual_frames,
        stats.drops,
    )
}

/// Runs one loopback pass: the audio side drives `process_block` on the main thread while a
/// scoped visual thread drains the ring through `TapConsumer`, feeds a fake 60 fps transport
/// clock to the loaded `ShowHost` and sends a MIDI note every ~0.5 s of fake time.
fn run_rt_loopback(show_text: Option<&str>, show_label: &'static str) -> RtLoopbackStats {
    let plugin = OwbShowPlug::default();
    if let Some(text) = show_text {
        plugin
            .load_owb(text)
            .expect("the showcase fixture loads into the plugin");
    }
    let ring = plugin.ring();
    let show = plugin.show();
    let drops_before = ring.drops();

    let (expected_left, expected_right) = rt_audio_block(RT_LOOPBACK_FRAMES);
    let mut left_buf = vec![0.0f32; RT_LOOPBACK_FRAMES];
    let mut right_buf = vec![0.0f32; RT_LOOPBACK_FRAMES];

    let visual_alive = AtomicBool::new(false);
    let audio_done = AtomicBool::new(false);
    let release_visual = AtomicBool::new(false);

    let mut timings: Vec<u32> = Vec::with_capacity(RT_LOOPBACK_BLOCKS);
    let mut pushed_total: u64 = 0;
    let wall_start = Instant::now();

    let visual_counts = std::thread::scope(|scope| -> VisualCounts {
        let ring_for_visual = Arc::clone(&ring);
        let show_for_visual = Arc::clone(&show);
        let audio_done_ref = &audio_done;
        let release_visual_ref = &release_visual;
        let visual_alive_ref = &visual_alive;
        let handle = scope.spawn(move || -> VisualCounts {
            // Move the shared flags in as references so the main thread keeps its own.
            let audio_done = audio_done_ref;
            let release_visual = release_visual_ref;
            let visual_alive = visual_alive_ref;
            let mut consumer = TapConsumer::new(48_000.0, TapSettings::default());
            let mut frames: Vec<TapFrame> = Vec::with_capacity(64);
            let mut iterations = 0u64;
            let mut frames_total = 0u64;
            let mut beat = 0.0f64;

            visual_alive.store(true, Ordering::Release);
            while !audio_done.load(Ordering::Acquire) {
                frames.clear();
                let n = consumer.drain(&ring_for_visual, &mut frames);
                frames_total += n as u64;

                let mut host = show_for_visual
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // Fake 60 fps at 120 bpm: 2 beats/s → 1/30 beat per visual iteration.
                let clock = block_clock(true, beat);
                let _ = host.feed_transport(&clock);
                if iterations % 30 == 0 {
                    let msg = note_on(60, 100);
                    let _ = host.handle_midi(&msg, 0.0);
                }
                drop(host);

                beat += 2.0 / 60.0;
                iterations += 1;
            }
            // Wait until the audio side has observed us still alive after its loop ended.
            while !release_visual.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            frames.clear();
            let n = consumer.drain(&ring_for_visual, &mut frames);
            frames_total += n as u64;
            visual_alive.store(false, Ordering::Release);
            VisualCounts {
                iterations,
                frames: frames_total,
            }
        });

        while !visual_alive.load(Ordering::Acquire) && !handle.is_finished() {
            std::thread::yield_now();
        }

        for block in 0..RT_LOOPBACK_BLOCKS {
            left_buf.copy_from_slice(&expected_left);
            right_buf.copy_from_slice(&expected_right);
            let (pushed, elapsed) = {
                let mut channels: [&mut [f32]; 2] = [&mut left_buf, &mut right_buf];
                let t0 = Instant::now();
                let pushed = process_block(&ring, &mut channels);
                (pushed, t0.elapsed())
            };
            timings.push(elapsed.as_micros().min(u32::MAX as u128) as u32);
            pushed_total += pushed as u64;
            assert!(
                f32_bits_equal(&left_buf, &expected_left),
                "block {block}: left channel was not bit-identical after process_block"
            );
            assert!(
                f32_bits_equal(&right_buf, &expected_right),
                "block {block}: right channel was not bit-identical after process_block"
            );
        }

        audio_done.store(true, Ordering::Release);
        assert!(
            visual_alive.load(Ordering::Acquire),
            "the audio loop must finish while the visual thread is still running"
        );
        release_visual.store(true, Ordering::Release);
        handle
            .join()
            .unwrap_or_else(|_| panic!("visual thread panicked mid-loopback"))
    });

    let wall_ms = wall_start.elapsed().as_secs_f64() * 1_000.0;
    let drops = ring.drops().saturating_sub(drops_before);
    let requested = (RT_LOOPBACK_BLOCKS * RT_LOOPBACK_FRAMES * 2) as u64;

    assert_eq!(
        pushed_total + drops,
        requested,
        "every requested sample was either pushed or counted as a drop"
    );
    assert_eq!(pushed_total % 2, 0, "interleaved pushes stay whole frames");
    assert_eq!(drops % 2, 0, "drops are whole stereo pairs");
    assert!(
        ring.is_empty(),
        "the visual thread's final drain must empty the ring"
    );
    assert!(
        visual_counts.iterations > 0,
        "the visual thread ran at least one iteration"
    );
    assert!(
        visual_counts.frames > 0,
        "the visual thread produced tap frames from the pushed audio"
    );
    {
        let host = show.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if show_text.is_some() {
            assert!(host.is_loaded(), "the showcase show is loaded");
            assert!(
                host.is_playing(),
                "feed_transport started the showcase show"
            );
        } else {
            assert!(!host.is_loaded(), "the baseline has no show loaded");
        }
    }
    assert!(
        wall_ms.is_finite() && wall_ms > 0.0,
        "wall time must be finite and positive"
    );

    let total_us: u64 = timings.iter().map(|&us| u64::from(us)).sum();
    let mean_us = total_us as f64 / timings.len() as f64;
    timings.sort_unstable();
    let p95_rank = (timings.len() * 95 + 99) / 100;
    let p95_index = p95_rank.clamp(1, timings.len()) - 1;
    RtLoopbackStats {
        blocks: RT_LOOPBACK_BLOCKS,
        samples: RT_LOOPBACK_FRAMES,
        min_us: timings[0],
        mean_us,
        p95_us: timings[p95_index],
        max_us: *timings.last().unwrap_or(&0),
        show: show_label,
        visual_iters: visual_counts.iterations,
        visual_frames: visual_counts.frames,
        drops,
        pushed: pushed_total,
        requested,
        wall_ms,
    }
}

#[test]
fn rt_loopback_audio_callback_independent_of_show() {
    let baseline = run_rt_loopback(None, "none");
    println!("RT-LOOPBACK {}", rt_loopback_json(&baseline));

    let loaded = run_rt_loopback(Some(SHOWCASE_OWB), RT_LOOPBACK_SHOW);
    println!("RT-LOOPBACK {}", rt_loopback_json(&loaded));

    for stats in [&baseline, &loaded] {
        assert_eq!(stats.blocks, RT_LOOPBACK_BLOCKS);
        assert_eq!(stats.samples, RT_LOOPBACK_FRAMES);
        assert_eq!(stats.pushed + stats.drops, stats.requested);
        assert!(stats.wall_ms.is_finite() && stats.wall_ms > 0.0);
        assert!(
            stats.mean_us < 5_000.0,
            "{}: mean block time {:.1} us is above the 5000 us sanity guard",
            stats.show,
            stats.mean_us
        );
        assert!(stats.min_us <= stats.p95_us && stats.p95_us <= stats.max_us);
        assert!(stats.visual_iters > 0);
        assert!(stats.visual_frames > 0);
    }
}

// --- editor preview core (preview settings in state + ScopePreview/ShowPreview) -----

/// Golden text of the default [`PreviewSettings`], fields in declared order.
const DEFAULT_PREVIEW_SETTINGS_JSON: &str = r#"{"raster":256,"fps":30.0,"fullscreen":false}"#;

/// A valid non-default preview settings value for round-trip tests.
fn non_default_preview_settings() -> PreviewSettings {
    PreviewSettings {
        raster: 128,
        fps: 60.0,
        fullscreen: false,
    }
}

/// RGB of the pixel at (`col`, `row`) in an RGB8 frame of `raster` edge pixels.
fn pixel(frame: &[u8], raster: u32, col: u32, row: u32) -> [u8; 3] {
    let index = (row as usize * raster as usize + col as usize) * 3;
    let slice = frame.get(index..index + 3).expect("pixel inside the frame");
    [slice[0], slice[1], slice[2]]
}

/// Number of non-zero bytes in a frame (zero == fully cleared background).
fn nonzero_bytes(frame: &[u8]) -> usize {
    frame.iter().filter(|byte| **byte != 0).count()
}

#[test]
fn preview_settings_defaults_validation_and_state_round_trip() {
    let defaults = PreviewSettings::default();
    assert_eq!(DEFAULT_PREVIEW_RASTER, 256);
    assert_eq!(DEFAULT_PREVIEW_FPS, 30.0);
    assert_eq!(
        defaults,
        PreviewSettings {
            raster: 256,
            fps: 30.0,
            fullscreen: false,
        }
    );
    assert_eq!(defaults.validate(), Ok(()));
    assert_eq!(
        serde_json::to_string(&defaults).expect("the default preview settings serialise"),
        DEFAULT_PREVIEW_SETTINGS_JSON,
        "the default PreviewSettings text is pinned in declared field order"
    );

    let mut params = ShowParams::default();
    assert_eq!(
        params.preview_settings(),
        defaults,
        "a fresh plugin starts with the default preview settings"
    );
    let fresh_fields = params.serialize_fields();
    assert_eq!(
        fresh_fields.get(STATE_PREVIEW_KEY).map(String::as_str),
        Some(DEFAULT_PREVIEW_SETTINGS_JSON),
        "the preview settings are persisted as JSON under \"preview\""
    );

    // Bad ranges and non-finite fps are rejected by validate and by the setter, leaving the
    // previous settings untouched.
    for bad in [
        PreviewSettings {
            raster: 0,
            ..defaults
        },
        PreviewSettings {
            raster: 31,
            ..defaults
        },
        PreviewSettings {
            raster: 1025,
            ..defaults
        },
        PreviewSettings {
            fps: 0.0,
            ..defaults
        },
        PreviewSettings {
            fps: 0.5,
            ..defaults
        },
        PreviewSettings {
            fps: 240.5,
            ..defaults
        },
        PreviewSettings {
            fps: -30.0,
            ..defaults
        },
        PreviewSettings {
            fps: f64::NAN,
            ..defaults
        },
        PreviewSettings {
            fps: f64::INFINITY,
            ..defaults
        },
    ] {
        assert!(
            bad.validate().is_err(),
            "invalid preview settings must fail validation: {bad:?}"
        );
        assert!(
            params.set_preview_settings(bad).is_err(),
            "set_preview_settings rejects invalid settings: {bad:?}"
        );
        assert_eq!(
            params.preview_settings(),
            defaults,
            "a rejected setter call leaves the previous preview settings untouched"
        );
    }

    // Boundaries are inclusive.
    for good in [
        PreviewSettings {
            raster: 32,
            ..defaults
        },
        PreviewSettings {
            raster: 1024,
            ..defaults
        },
        PreviewSettings {
            fps: 1.0,
            ..defaults
        },
        PreviewSettings {
            fps: 240.0,
            ..defaults
        },
    ] {
        assert_eq!(
            good.validate(),
            Ok(()),
            "boundary value must be valid: {good:?}"
        );
        params
            .set_preview_settings(good)
            .expect("boundary preview settings are accepted");
    }

    // Set -> save -> restore round trip.
    let custom = non_default_preview_settings();
    params
        .set_preview_settings(custom)
        .expect("the non-default preview settings are valid");
    assert_eq!(params.preview_settings(), custom);
    let saved = params.serialize_fields();
    assert_eq!(
        saved.get(STATE_PREVIEW_KEY).map(String::as_str),
        Some(r#"{"raster":128,"fps":60.0,"fullscreen":false}"#),
        "the custom preview settings serialise in declared field order"
    );
    let restored = ShowParams::default();
    restored.deserialize_fields(&saved);
    assert_eq!(
        restored.preview_settings(),
        custom,
        "set -> save -> restore returns the same preview settings"
    );
    assert_eq!(
        restored.serialize_fields().get(STATE_PREVIEW_KEY),
        saved.get(STATE_PREVIEW_KEY),
        "deserialize -> serialize reproduces the exact preview JSON"
    );
    let restored_again = ShowParams::default();
    restored_again
        .deserialize_state(&saved)
        .expect("the saved state is accepted");
    assert_eq!(restored_again.preview_settings(), custom);

    // A legacy state (six param values only: no "preview") loads and resets any non-default
    // preview settings to the defaults; a partial object fills the omitted field.
    let mut legacy = BTreeMap::new();
    for id in SHOW_PARAM_IDS {
        legacy.insert(id.to_string(), "0".to_string());
    }
    assert!(!legacy.contains_key(STATE_PREVIEW_KEY));
    let mut reset = ShowParams::default();
    reset
        .set_preview_settings(custom)
        .expect("the non-default preview settings are valid");
    reset
        .deserialize_state(&legacy)
        .expect("a legacy state without a preview field still loads");
    assert_eq!(
        reset.preview_settings(),
        defaults,
        "a missing preview field loads the defaults"
    );

    let mut partial = legacy.clone();
    partial.insert(
        STATE_PREVIEW_KEY.to_string(),
        r#"{"raster":64}"#.to_string(),
    );
    reset
        .deserialize_state(&partial)
        .expect("a partial preview object loads with defaults for the missing field");
    assert_eq!(
        reset.preview_settings(),
        PreviewSettings {
            raster: 64,
            ..defaults
        }
    );

    // Malformed preview state rejects the whole state and leaves the previous show, param
    // snapshot and preview settings untouched.
    let mut seeded = BTreeMap::new();
    seeded.insert(STATE_OWB_KEY.to_string(), SHOWCASE_OWB.to_string());
    for id in SHOW_PARAM_IDS {
        seeded.insert(id.to_string(), "0".to_string());
    }
    seeded.insert(
        STATE_PREVIEW_KEY.to_string(),
        r#"{"raster":128,"fps":60.0}"#.to_string(),
    );
    reset
        .deserialize_state(&seeded)
        .expect("the showcase show and preview settings load");
    let baseline = reset.serialize_fields();

    let malformed_preview = [
        ("garbage JSON", "{ this is not json"),
        ("unknown key", r#"{"raster":128,"unknown":1}"#),
        ("null raster", r#"{"raster":null}"#),
        ("string raster", r#"{"raster":"128"}"#),
        ("raster out of range", r#"{"raster":16}"#),
        ("zero fps", r#"{"fps":0.0}"#),
        ("fps too fast", r#"{"fps":300.0}"#),
    ];
    for (label, preview_json) in malformed_preview {
        let mut bad = baseline.clone();
        bad.insert(STATE_PREVIEW_KEY.to_string(), preview_json.to_string());
        // Also change the parameter snapshot: none of the state may be half-applied.
        bad.insert("show.scene".to_string(), "5".to_string());

        let err = reset
            .deserialize_state(&bad)
            .expect_err(&format!("{label}: the state is rejected"));
        assert!(!err.is_empty(), "{label}: the error is described");
        assert_eq!(
            reset.serialize_fields(),
            baseline,
            "{label}: deserialize_state leaves the show and preview state untouched"
        );

        reset.deserialize_fields(&bad);
        assert_eq!(
            reset.serialize_fields(),
            baseline,
            "{label}: the trait hook leaves the show and preview state untouched"
        );
    }
}

#[test]
fn scope_preview_maps_centre_and_corners() {
    let settings = PreviewSettings::default();
    let raster = settings.raster;
    let mut preview = ScopePreview::new(settings).expect("the default settings are valid");

    assert_eq!(
        preview.frame_rgb().len(),
        (raster * raster * 3) as usize,
        "the frame is raster * raster * 3 RGB8 bytes"
    );
    assert_eq!(preview.settings(), settings);
    assert_eq!(
        nonzero_bytes(preview.frame_rgb()),
        0,
        "a new frame is cleared to the black background"
    );

    preview.draw_interleaved(&[0.0, 0.0]);
    assert_eq!(
        pixel(preview.frame_rgb(), raster, raster / 2, raster / 2),
        [32, 96, 64],
        "(0, 0) maps to the centre pixel and adds the trace colour once"
    );
    assert_eq!(
        nonzero_bytes(preview.frame_rgb()),
        3,
        "only the centre pixel was lit"
    );

    // The four corners: x = left, y = right, Y up (-1, +1) is top-left.
    preview.clear();
    assert_eq!(
        nonzero_bytes(preview.frame_rgb()),
        0,
        "clear resets the frame"
    );
    preview.draw_interleaved(&[-1.0, 1.0, 1.0, 1.0, -1.0, -1.0, 1.0, -1.0]);
    let last = raster - 1;
    assert_ne!(
        pixel(preview.frame_rgb(), raster, 0, 0),
        [0, 0, 0],
        "(-1, +1) is the top-left corner"
    );
    assert_ne!(
        pixel(preview.frame_rgb(), raster, last, 0),
        [0, 0, 0],
        "(+1, +1) is the top-right corner"
    );
    assert_ne!(
        pixel(preview.frame_rgb(), raster, 0, last),
        [0, 0, 0],
        "(-1, -1) is the bottom-left corner"
    );
    assert_ne!(
        pixel(preview.frame_rgb(), raster, last, last),
        [0, 0, 0],
        "(+1, -1) is the bottom-right corner"
    );
    assert_eq!(
        pixel(preview.frame_rgb(), raster, raster / 2, raster / 2),
        [0, 0, 0],
        "the centre stays dark when only corners are drawn"
    );
    assert_eq!(
        nonzero_bytes(preview.frame_rgb()),
        12,
        "exactly four pixels lit"
    );

    // Out-of-range values clamp to the edges.
    preview.clear();
    preview.draw_interleaved(&[2.0, -2.0]);
    assert_eq!(
        pixel(preview.frame_rgb(), raster, last, last),
        [32, 96, 64],
        "out-of-range pairs clamp to the bottom-right corner"
    );

    // An odd trailing sample and non-finite pairs are ignored.
    preview.clear();
    preview.draw_interleaved(&[0.0, 0.0, 1.0]);
    assert_eq!(
        nonzero_bytes(preview.frame_rgb()),
        3,
        "an odd trailing sample is ignored"
    );
    preview.clear();
    preview.draw_interleaved(&[f32::NAN, 0.0, 0.0, f32::INFINITY]);
    assert_eq!(
        nonzero_bytes(preview.frame_rgb()),
        0,
        "non-finite pairs draw nothing"
    );
}

#[test]
fn scope_preview_is_deterministic_bit_for_bit() {
    let settings = PreviewSettings {
        raster: 64,
        fps: 30.0,
        fullscreen: false,
    };
    let mut input = Vec::with_capacity(2048);
    for i in 0..1024u32 {
        let x = (i as f32 / 1023.0) * 2.0 - 1.0;
        let y = ((i * 37) % 401) as f32 / 200.0 - 1.0;
        input.push(x);
        input.push(y);
    }

    let mut first = ScopePreview::new(settings).expect("valid settings");
    first.draw_interleaved(&input);
    let mut second = ScopePreview::new(settings).expect("valid settings");
    second.draw_interleaved(&input);
    assert_eq!(
        first.frame_rgb(),
        second.frame_rgb(),
        "identical settings and input produce bit-for-bit identical frames"
    );

    first.clear();
    first.draw_interleaved(&input);
    assert_eq!(
        first.frame_rgb(),
        second.frame_rgb(),
        "clear + redraw reproduces the same frame bit for bit"
    );

    // Drawing accumulates brightness into the current frame until saturation.
    let once = second.frame_rgb().to_vec();
    second.draw_interleaved(&input);
    assert_ne!(
        second.frame_rgb(),
        once.as_slice(),
        "a second pass without clear brightens the trace"
    );
}

#[test]
fn scope_preview_set_settings_resizes_and_rejects_bad() {
    let mut preview = ScopePreview::new(PreviewSettings {
        raster: 32,
        fps: 30.0,
        fullscreen: false,
    })
    .expect("valid settings");
    preview.draw_interleaved(&[0.0, 0.0]);
    assert_eq!(nonzero_bytes(preview.frame_rgb()), 3);

    let bad = PreviewSettings {
        raster: 31,
        fps: 30.0,
        fullscreen: false,
    };
    assert!(preview.set_settings(bad).is_err());
    assert_eq!(
        preview.settings().raster,
        32,
        "a rejected set_settings leaves the settings untouched"
    );
    assert_eq!(preview.frame_rgb().len(), 32 * 32 * 3);
    assert_eq!(
        nonzero_bytes(preview.frame_rgb()),
        3,
        "a rejected set_settings leaves the frame untouched"
    );

    let resized = PreviewSettings {
        raster: 64,
        fps: 60.0,
        fullscreen: false,
    };
    preview
        .set_settings(resized)
        .expect("the resized settings are valid");
    assert_eq!(preview.settings(), resized);
    assert_eq!(preview.frame_rgb().len(), 64 * 64 * 3);
    assert_eq!(
        nonzero_bytes(preview.frame_rgb()),
        0,
        "set_settings resets the frame to the cleared background at the new raster"
    );
}

#[test]
fn show_preview_drains_the_ring_and_draws() {
    let settings = PreviewSettings {
        raster: 64,
        fps: 30.0,
        fullscreen: false,
    };
    let frames = 512usize;
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    for i in 0..frames {
        let t = (i as f32 / (frames - 1) as f32) * 2.0 - 1.0;
        left.push(t);
        right.push(t * t * 2.0 - 1.0);
    }

    let run = || -> (usize, Vec<u8>) {
        let ring = Ring::new(1 << 14);
        assert_eq!(ring.push_interleaved(&left, &right), frames * 2);
        let show = Arc::new(Mutex::new(ShowHost::new()));
        let mut preview = ShowPreview::new(48_000.0, settings).expect("valid settings");
        let drawn = preview.step(&ring, &show);
        assert!(ring.is_empty(), "step drains every queued sample");
        assert_eq!(preview.settings(), settings);
        assert_eq!(preview.frame_rgb().len(), 64 * 64 * 3);
        (drawn, preview.frame_rgb().to_vec())
    };

    let (drawn, frame) = run();
    assert_eq!(
        drawn,
        frames * 2,
        "every pushed stereo sample was drawn by the step"
    );
    assert!(
        frame.iter().any(|byte| *byte != 0),
        "the drained trace lit pixels in the frame"
    );

    let (drawn_again, frame_again) = run();
    assert_eq!(drawn_again, drawn, "the repeat run drains the same count");
    assert_eq!(
        frame_again, frame,
        "the same input produces the identical frame on a repeat run"
    );
}

#[test]
fn show_preview_with_empty_ring_draws_nothing() {
    let settings = PreviewSettings {
        raster: 32,
        fps: 30.0,
        fullscreen: false,
    };
    let ring = Ring::new(1024);
    let mut host = ShowHost::new();
    host.load_owb(MINI_SHOW_OWB).expect("the mini show loads");
    let show = Arc::new(Mutex::new(host));

    let mut preview = ShowPreview::new(48_000.0, settings).expect("valid settings");
    assert_eq!(
        preview.step(&ring, &show),
        0,
        "an empty ring draws no sample"
    );
    assert_eq!(
        nonzero_bytes(preview.frame_rgb()),
        0,
        "an empty ring leaves a blank frame"
    );
    {
        let host = show.lock().expect("show host lock");
        assert!(
            host.is_playing(),
            "the preview step feeds the loaded show's transport at the preview fps"
        );
    }

    // After a drawn step, an empty ring still yields a blank frame (the step clears first).
    let mut preview = ShowPreview::new(48_000.0, settings).expect("valid settings");
    let filled = Ring::new(1024);
    assert_eq!(filled.push_slice(&[0.5, 0.5]), 2);
    assert_eq!(preview.step(&filled, &show), 2);
    assert!(nonzero_bytes(preview.frame_rgb()) > 0);
    let empty = Ring::new(1024);
    assert_eq!(preview.step(&empty, &show), 0);
    assert_eq!(
        nonzero_bytes(preview.frame_rgb()),
        0,
        "an empty step leaves the frame cleared to the background"
    );
}

#[test]
fn show_preview_bad_settings_is_err() {
    let bad_settings = [
        PreviewSettings {
            raster: 0,
            fps: 30.0,
            fullscreen: false,
        },
        PreviewSettings {
            raster: 31,
            fps: 30.0,
            fullscreen: false,
        },
        PreviewSettings {
            raster: 1025,
            fps: 30.0,
            fullscreen: false,
        },
        PreviewSettings {
            raster: 256,
            fps: 0.0,
            fullscreen: false,
        },
        PreviewSettings {
            raster: 256,
            fps: 0.99,
            fullscreen: false,
        },
        PreviewSettings {
            raster: 256,
            fps: 240.1,
            fullscreen: false,
        },
        PreviewSettings {
            raster: 256,
            fps: f64::NAN,
            fullscreen: false,
        },
        PreviewSettings {
            raster: 256,
            fps: f64::INFINITY,
            fullscreen: false,
        },
    ];
    for bad in bad_settings {
        assert!(bad.validate().is_err(), "invalid settings: {bad:?}");
        assert!(
            ScopePreview::new(bad).is_err(),
            "ScopePreview::new rejects invalid settings: {bad:?}"
        );
        assert!(
            ShowPreview::new(48_000.0, bad).is_err(),
            "ShowPreview::new rejects invalid settings: {bad:?}"
        );
    }

    for good in [
        PreviewSettings {
            raster: 32,
            fps: 1.0,
            fullscreen: false,
        },
        PreviewSettings {
            raster: 1024,
            fps: 240.0,
            fullscreen: false,
        },
        PreviewSettings::default(),
    ] {
        let preview =
            ShowPreview::new(48_000.0, good).expect("valid boundary settings construct a preview");
        assert_eq!(preview.settings(), good);
    }

    // A non-finite or non-positive sample rate falls back to 48 kHz instead of failing.
    let preview = ShowPreview::new(
        f64::NAN,
        PreviewSettings {
            raster: 32,
            fps: 30.0,
            fullscreen: false,
        },
    )
    .expect("a bad sample rate falls back to the fallback rate");
    assert_eq!(preview.settings().raster, 32);
}

// --- preview pacing/counters + persisted fullscreen toggle --------------------------

#[test]
fn show_preview_interval_matches_the_settings_fps() {
    let at_30 = ShowPreview::new(
        48_000.0,
        PreviewSettings {
            raster: 32,
            fps: 30.0,
            fullscreen: false,
        },
    )
    .expect("30 fps settings are valid");
    let ms_30 = at_30.interval().as_secs_f64() * 1000.0;
    assert!(
        (ms_30 - 33.33).abs() < 0.02,
        "30 fps interval is 33.33 ms, got {ms_30} ms"
    );
    assert_eq!(at_30.interval(), Duration::from_secs_f64(1.0 / 30.0));

    let at_60 = ShowPreview::new(
        48_000.0,
        PreviewSettings {
            raster: 32,
            fps: 60.0,
            fullscreen: false,
        },
    )
    .expect("60 fps settings are valid");
    let ms_60 = at_60.interval().as_secs_f64() * 1000.0;
    assert!(
        (ms_60 - 16.67).abs() < 0.02,
        "60 fps interval is 16.67 ms, got {ms_60} ms"
    );
    assert_eq!(at_60.interval(), Duration::from_secs_f64(1.0 / 60.0));
}

#[test]
fn show_preview_counts_frames_and_clears_the_frame() {
    let settings = PreviewSettings {
        raster: 32,
        fps: 30.0,
        fullscreen: false,
    };
    let show = Arc::new(Mutex::new(ShowHost::new()));
    let mut preview = ShowPreview::new(48_000.0, settings).expect("valid settings");
    assert_eq!(preview.frames(), 0, "a fresh preview has completed no step");

    let empty = Ring::new(1024);
    assert_eq!(preview.step(&empty, &show), 0);
    assert_eq!(preview.frames(), 1, "step counts a completed call");

    let filled = Ring::new(1024);
    assert_eq!(filled.push_slice(&[0.25, 0.5, -0.5, 0.25]), 4);
    assert_eq!(preview.step(&filled, &show), 4);
    assert_eq!(preview.frames(), 2);
    assert!(
        nonzero_bytes(preview.frame_rgb()) > 0,
        "the drawn step lit pixels"
    );

    preview.clear_frame();
    assert_eq!(
        nonzero_bytes(preview.frame_rgb()),
        0,
        "clear_frame clears the raster to the background"
    );
    assert_eq!(
        preview.frames(),
        2,
        "clear_frame keeps the completed-step counter"
    );

    // The counter keeps counting after a clear.
    assert_eq!(preview.step(&empty, &show), 0);
    assert_eq!(preview.frames(), 3);
}

#[test]
fn preview_settings_fullscreen_defaults_false_and_round_trips_in_state() {
    let defaults = PreviewSettings::default();
    assert!(!defaults.fullscreen, "fullscreen defaults to false");
    assert_eq!(
        serde_json::to_string(&defaults).expect("the default preview settings serialise"),
        r#"{"raster":256,"fps":30.0,"fullscreen":false}"#,
        "fullscreen is the last golden JSON field"
    );

    // Old JSON without the field still loads, `fullscreen` defaulting to false.
    let old: PreviewSettings =
        serde_json::from_str(r#"{"raster":128,"fps":60.0}"#).expect("old JSON loads");
    assert!(!old.fullscreen);
    assert_eq!(
        old,
        PreviewSettings {
            raster: 128,
            fps: 60.0,
            fullscreen: false,
        }
    );

    let mut params = ShowParams::default();
    let mut legacy_state = BTreeMap::new();
    for id in SHOW_PARAM_IDS {
        legacy_state.insert(id.to_string(), "0".to_string());
    }
    legacy_state.insert(
        STATE_PREVIEW_KEY.to_string(),
        r#"{"raster":128,"fps":60.0}"#.to_string(),
    );
    params
        .deserialize_state(&legacy_state)
        .expect("an old preview JSON without fullscreen still loads");
    assert_eq!(params.preview_settings(), old);

    // `fullscreen: true` survives serialize_state -> deserialize_state.
    let full = PreviewSettings {
        raster: 128,
        fps: 60.0,
        fullscreen: true,
    };
    params
        .set_preview_settings(full)
        .expect("fullscreen settings are valid");
    let saved = params.serialize_state();
    assert_eq!(
        saved.get(STATE_PREVIEW_KEY).map(String::as_str),
        Some(r#"{"raster":128,"fps":60.0,"fullscreen":true}"#),
        "fullscreen: true is persisted in the preview JSON"
    );
    let restored = ShowParams::default();
    restored
        .deserialize_state(&saved)
        .expect("the fullscreen state loads");
    assert_eq!(restored.preview_settings(), full);
    assert!(restored.preview_settings().fullscreen);
    assert_eq!(
        restored.serialize_state(),
        saved,
        "serialize_state -> deserialize_state -> serialize_state is stable"
    );

    // Unknown keys and wrong types are still rejected, leaving the previous state untouched.
    for (label, preview_json) in [
        (
            "unknown key",
            r#"{"raster":128,"fps":60.0,"fullscreen":true,"unknown":1}"#,
        ),
        (
            "integer fullscreen",
            r#"{"raster":128,"fps":60.0,"fullscreen":1}"#,
        ),
        (
            "null fullscreen",
            r#"{"raster":128,"fps":60.0,"fullscreen":null}"#,
        ),
    ] {
        let mut bad = saved.clone();
        bad.insert(STATE_PREVIEW_KEY.to_string(), preview_json.to_string());
        let err = restored
            .deserialize_state(&bad)
            .expect_err(&format!("{label}: the state is rejected"));
        assert!(!err.is_empty(), "{label}: the error is described");
        assert_eq!(
            restored.preview_settings(),
            full,
            "{label}: the previous preview settings are untouched"
        );
    }
}
