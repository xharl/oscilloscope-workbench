//! Host-free tests for the mix plugin: the timeline map is driven with synthetic
//! transports and pre-filled rings, the producer is pumped by hand, the state is round
//! tripped, and the post-mix tap is read back. No DAW and no audio device needed.

use super::*;
use owb_core::frame::Frame;
use owb_dsp::mix::MixGains;
use owb_graph::{Graph, Node};
use owb_project::{to_project_json, Cue, Ease, Oscillation, Project, Transition, TransitionKind};

/// Samples per frame of the fixture (one scan of `N` samples at `FS`).
const N: u32 = 2400;
/// The fixture's stream rate: one frame is 2400/48000 = 0.05 s.
const FS: f64 = 48_000.0;
/// The fixture's tempo: 120 bpm → one frame covers exactly 0.1 beat.
const BPM: f64 = 120.0;
/// Beats per frame in the fixture.
const BPF: f64 = 0.1;

fn graph(text: &str, n: f64) -> Graph {
    let mut g = Graph::new();
    let src = g.add_node(Node::new("src", "text").with_text(text));
    let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
    let scan = g.add_node(Node::new("scan", "scan").with_params(vec![n]));
    g.connect((src, 0), (fit, 0));
    g.connect((fit, 0), (scan, 0));
    g
}

/// A one-cue `.owb` scanning `N` samples per frame at `BPM`.
fn mini_owb() -> String {
    let mut p = Project::new("mix-fixture");
    p.bpm = BPM;
    p.oscillations = vec![Oscillation::new("a", graph("A", f64::from(N)))];
    p.cues = vec![Cue {
        oscillation: "a".into(),
        scene: None,
        length_beats: 4.0,
        transition: Transition::cut(),
    }];
    to_project_json(&p).expect("the fixture serialises")
}

/// A frame whose samples encode `(k, i)`: `x_i = k + i·0.001`, `y_i = -(k + i·0.001)`.
fn test_frame(k: u64) -> Frame {
    let n = N as usize;
    let mut xy = vec![0.0f32; 2 * n];
    for i in 0..n {
        let v = k as f32 + i as f32 * 0.001;
        xy[2 * i] = v;
        xy[2 * i + 1] = -v;
    }
    Frame {
        index: k,
        n: N,
        xy,
        z: None,
        generation: 0,
    }
}

fn tex_frame(frame: &Frame, i: usize) -> (f32, f32) {
    (frame.xy[2 * i], frame.xy[2 * i + 1])
}

fn shared_with_layout() -> Shared {
    let shared = Shared::new();
    shared.set_n(N);
    shared.set_fs(FS);
    shared
}

fn view(playing: bool, pos_beats: f64) -> BlockView {
    BlockView {
        playing,
        bpm: BPM,
        pos_beats,
        fs: FS,
    }
}

/// Process `len` samples of two channels through `rt` with no frame source (no document:
/// the ring is the only frame supply and a miss starves).
fn run(
    rt: &mut MixRt,
    shared: &Shared,
    v: BlockView,
    input_l: f32,
    input_r: f32,
    len: usize,
) -> (Vec<f32>, Vec<f32>) {
    run_with(rt, shared, v, input_l, input_r, len, &mut |_| None)
}

/// Process `len` samples of two channels through `rt`, with the deterministic frame
/// source the plugin supplies (render on a ring miss).
fn run_with(
    rt: &mut MixRt,
    shared: &Shared,
    v: BlockView,
    input_l: f32,
    input_r: f32,
    len: usize,
    render: &mut dyn FnMut(u64) -> Option<Frame>,
) -> (Vec<f32>, Vec<f32>) {
    let mut l = vec![input_l; len];
    let mut r = vec![input_r; len];
    rt.process(&mut [&mut l[..], &mut r[..]], &v, shared, render);
    (l, r)
}

// ---- the block cursor and the frame map ------------------------------------------------

#[test]
fn a_block_at_beat_zero_plays_frame_zero_sample_for_sample() {
    let (mut prod, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    for k in 0..4 {
        prod.push((k, test_frame(k))).unwrap();
    }
    let shared = shared_with_layout();
    let mut rt = MixRt::new(cons, None);
    rt.set_gains(MixGains::new([1.0, 1.0], [0.0, 0.0]));

    let (l, r) = run(&mut rt, &shared, view(true, 0.0), 0.0, 0.0, 16);
    let f0 = test_frame(0);
    for i in 0..16 {
        let (sx, sy) = tex_frame(&f0, i);
        assert_eq!(l[i], sx, "left sample {i}");
        assert_eq!(r[i], sy, "right sample {i}");
    }
    assert_eq!(shared.want(), 1, "the audio side asks for frame 1 next");
    assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
    assert_eq!(rt.jumps, 1, "the first block jumps onto frame 0");
}

#[test]
fn the_music_input_is_summed_with_per_channel_gains() {
    let (mut prod, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    prod.push((0, test_frame(0))).unwrap();
    let shared = shared_with_layout();
    let mut rt = MixRt::new(cons, None);
    rt.set_gains(MixGains::new([0.5, 0.25], [0.5, 0.25]));

    let (l, r) = run(&mut rt, &shared, view(true, 0.0), 1.0, -1.0, 16);
    let f0 = test_frame(0);
    for i in 0..16 {
        let (sx, sy) = tex_frame(&f0, i);
        assert!((l[i] - (sx * 0.5 + 0.5)).abs() < 1e-6, "X at {i}: {}", l[i]);
        assert!(
            (r[i] - (sy * 0.25 - 0.25)).abs() < 1e-6,
            "Y at {i}: {}",
            r[i]
        );
    }
}

#[test]
fn a_block_crossing_the_frame_end_rolls_onto_the_next_frame() {
    let (mut prod, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    prod.push((0, test_frame(0))).unwrap();
    prod.push((1, test_frame(1))).unwrap();
    let shared = shared_with_layout();
    let mut rt = MixRt::new(cons, None);
    rt.set_gains(MixGains::new([1.0, 1.0], [0.0, 0.0]));

    // 8 samples before the end of frame 0: N-8 = 2392 → beat 2392/2400 · 0.1.
    let beat = 2392.0 / N as f64 * BPF;
    let (l, r) = run(&mut rt, &shared, view(true, beat), 0.0, 0.0, 16);
    let f0 = test_frame(0);
    let f1 = test_frame(1);
    for i in 0..8 {
        assert_eq!((l[i], r[i]), tex_frame(&f0, 2392 + i), "tail of frame 0");
    }
    for i in 0..8 {
        assert_eq!((l[8 + i], r[8 + i]), tex_frame(&f1, i), "head of frame 1");
    }
    assert_eq!(shared.want(), 2, "after frame 1 is taken, want is 2");
}

#[test]
fn a_jump_lands_on_the_frame_and_sample_the_host_beat_asks_for() {
    let (mut prod, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    for k in 0..4 {
        prod.push((k, test_frame(k))).unwrap();
    }
    let shared = shared_with_layout();
    let mut rt = MixRt::new(cons, None);
    rt.set_gains(MixGains::new([1.0, 1.0], [0.0, 0.0]));

    // Beat 0.25 = frame 2, half way in (pos0 = 1200).
    let (l, r) = run(&mut rt, &shared, view(true, 0.25), 0.0, 0.0, 4);
    let f2 = test_frame(2);
    for i in 0..4 {
        assert_eq!((l[i], r[i]), tex_frame(&f2, 1200 + i), "sample {i}");
    }
    assert_eq!(shared.want(), 3, "asking for frame 3 next");
    assert_eq!(rt.jumps, 1);
}

#[test]
fn a_starved_frame_repeats_the_last_valid_frame_and_counts_the_underrun() {
    let (mut prod, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    // Only frame 0 is in the ring: rolling past its end starves on frame 1.
    prod.push((0, test_frame(0))).unwrap();
    let shared = shared_with_layout();
    let mut rt = MixRt::new(cons, None);
    rt.set_gains(MixGains::new([1.0, 1.0], [0.0, 0.0]));

    let beat = 2396.0 / N as f64 * BPF;
    let (l, r) = run(&mut rt, &shared, view(true, beat), 0.0, 0.0, 8);
    let f0 = test_frame(0);
    for i in 0..4 {
        assert_eq!((l[i], r[i]), tex_frame(&f0, 2396 + i), "tail of frame 0");
    }
    for i in 0..4 {
        // Starvation: the last valid frame repeats from its start.
        assert_eq!((l[4 + i], r[4 + i]), tex_frame(&f0, i), "repeat of frame 0");
    }
    assert_eq!(shared.underruns.load(Ordering::Relaxed), 1);
    assert_eq!(shared.want(), 1, "the same frame is asked for again");
}

#[test]
fn with_no_document_the_music_passes_at_its_gain() {
    let (_prod, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    let shared = Shared::new(); // n = 0: no document
    let mut rt = MixRt::new(cons, None);
    rt.set_gains(MixGains::new([1.0, 1.0], [0.25, 0.5]));

    let (l, r) = run(&mut rt, &shared, view(true, 0.0), 0.8, -0.4, 8);
    for i in 0..8 {
        assert!((l[i] - 0.2).abs() < 1e-6, "music only on X: {}", l[i]);
        assert!((r[i] - -0.2).abs() < 1e-6, "music only on Y: {}", r[i]);
    }
    assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
}

#[test]
fn non_finite_input_reads_as_zero() {
    let (mut prod, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    prod.push((0, test_frame(0))).unwrap();
    let shared = shared_with_layout();
    let mut rt = MixRt::new(cons, None);
    rt.set_gains(MixGains::new([1.0, 1.0], [1.0, 1.0]));

    let mut l = vec![f32::NAN, 0.5];
    let mut r = vec![f32::NAN, f32::INFINITY];
    rt.process(
        &mut [&mut l[..], &mut r[..]],
        &view(true, 0.0),
        &shared,
        &mut |_| None,
    );
    let f0 = test_frame(0);
    assert_eq!(l[0], tex_frame(&f0, 0).0, "NaN music left reads as 0");
    assert_eq!(r[0], tex_frame(&f0, 0).1, "NaN music right reads as 0");
    assert_eq!(l[1], tex_frame(&f0, 1).0 + 0.5);
    assert!(r[1].is_finite(), "Inf music right reads as 0");
}

#[test]
fn a_gain_change_ramps_per_sample() {
    let (mut prod, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    prod.push((0, test_frame(0))).unwrap();
    let shared = shared_with_layout();
    let mut rt = MixRt::new(cons, None);
    rt.set_ramp_len(4);
    rt.set_gains(MixGains::new([0.0, 0.0], [0.0, 0.0]));

    let (l, _r) = run(&mut rt, &shared, view(true, 0.0), 0.0, 0.0, 5);
    let f0 = test_frame(0);
    // From the default sum (shape 1) to 0 over 4 samples: 0.75, 0.5, 0.25, 0, 0.
    let want = [0.75f32, 0.5, 0.25, 0.0, 0.0];
    for i in 0..5 {
        let sx = tex_frame(&f0, i).0;
        assert!(
            (l[i] - sx * want[i]).abs() < 1e-6,
            "sample {i}: {} != {}",
            l[i],
            sx * want[i]
        );
    }
}

#[test]
fn the_tap_carries_the_post_mix_output() {
    let (mut prod, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    prod.push((0, test_frame(0))).unwrap();
    let (tap_prod, mut tap_cons) = rtrb::RingBuffer::<f32>::new(1024);
    let shared = shared_with_layout();
    let mut rt = MixRt::new(cons, Some(tap_prod));
    rt.set_gains(MixGains::new([1.0, 1.0], [0.5, 0.5]));

    let (l, r) = run(&mut rt, &shared, view(true, 0.0), 0.25, -0.25, 8);
    let f0 = test_frame(0);
    for i in 0..8 {
        let tap_l = tap_cons.pop().expect("a tapped left sample");
        let tap_r = tap_cons.pop().expect("a tapped right sample");
        assert_eq!(tap_l, l[i], "the tap is the output, sample {i} left");
        assert_eq!(tap_r, r[i], "the tap is the output, sample {i} right");
        assert_eq!(
            l[i],
            tex_frame(&f0, i).0 + 0.125,
            "post-mix: shape + music·g"
        );
    }
}

#[test]
fn stopped_transport_freezes_the_cursor_but_still_mixes() {
    let (mut prod, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    for k in 0..4 {
        prod.push((k, test_frame(k))).unwrap();
    }
    let shared = shared_with_layout();
    let mut rt = MixRt::new(cons, None);
    rt.set_gains(MixGains::new([1.0, 1.0], [1.0, 1.0]));

    // Stopped at beat 0.15 → frame 1, sample 1200; playing = false.
    let (l1, _) = run(&mut rt, &shared, view(false, 0.15), 0.0, 0.0, 4);
    let (l2, _) = run(&mut rt, &shared, view(false, 0.15), 0.0, 0.0, 4);
    let f1 = test_frame(1);
    for i in 0..4 {
        assert_eq!(l1[i], tex_frame(&f1, 1200 + i).0, "held sample {i}");
        // The frame loops while the transport is stopped: the picture holds, the music runs.
        assert_eq!(
            l2[i],
            tex_frame(&f1, 1204 + i).0,
            "held sample {i} of block 2"
        );
    }
}

// ---- offline parity: the live path == the `owb project render --music` rule ------------

#[test]
fn live_output_matches_the_offline_rule_sample_for_sample() {
    // The offline render evaluates frame k at beat (k + 0.5) · bpf and takes bed samples
    // k·n .. k·n+n. Drive MixRt over three full frames of the host stream with frames
    // rendered at that rule and a music bed aligned at sample 0, and compare every
    // output sample with shape·gs + music·gm.
    let mut timeline = build_timeline(&mini_owb()).expect("the fixture compiles");
    let bpf = (N as f64 / FS) * (BPM / 60.0);
    assert!(
        (bpf - BPF).abs() < 1e-12,
        "the fixture covers exactly 0.1 beat per frame"
    );
    // Four frames are rendered: three are compared, the fourth is what the cursor rolls
    // onto at the very last sample (so the run ends without a starvation count).
    let frames: Vec<Frame> = (0..4)
        .map(|k| {
            timeline
                .engine
                .frame_at((k as f64 + 0.5) * bpf)
                .expect("frame renders")
        })
        .collect();

    // The music bed: 0.3·sin per channel, stereo-linked (the same on both channels here).
    let total = 3 * N as usize;
    let bed: Vec<f32> = (0..total).map(|i| 0.3 * (i as f32 * 0.017).sin()).collect();

    let (mut prod, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    for (k, frame) in frames.iter().enumerate() {
        prod.push((k as u64, frames_clone(frame))).unwrap();
    }
    let shared = shared_with_layout();
    let mut rt = MixRt::new(cons, None);
    let gains = MixGains::new([0.7, 0.7], [0.5, 0.5]);
    rt.set_gains(gains);

    const BLOCK: usize = 128;
    let mut offset = 0usize;
    while offset < total {
        let len = BLOCK.min(total - offset);
        let mut l: Vec<f32> = bed[offset..offset + len].to_vec();
        let mut r: Vec<f32> = bed[offset..offset + len].to_vec();
        // Beat at the block's first sample (the host's pos_beats).
        let beat = offset as f64 / FS * (BPM / 60.0);
        rt.process(
            &mut [&mut l[..], &mut r[..]],
            &view(true, beat),
            &shared,
            &mut |_| None,
        );
        for i in 0..len {
            let s = offset + i;
            let k = s / N as usize;
            let j = s % N as usize;
            let want_l = frames[k].xy[2 * j] * 0.7 + bed[s] * 0.5;
            let want_r = frames[k].xy[2 * j + 1] * 0.7 + bed[s] * 0.5;
            assert!(
                (l[i] - want_l).abs() < 1e-5,
                "X at sample {s} (frame {k}, sample {j}): {} != {want_l}",
                l[i]
            );
            assert!(
                (r[i] - want_r).abs() < 1e-5,
                "Y at sample {s}: {} != {want_r}",
                r[i]
            );
        }
        offset += len;
    }
    assert_eq!(shared.underruns.load(Ordering::Relaxed), 0, "no starvation");
}

/// A deep copy of a frame (the ring takes ownership of what it is handed).
fn frames_clone(frame: &Frame) -> Frame {
    Frame {
        index: frame.index,
        n: frame.n,
        xy: frame.xy.clone(),
        z: frame.z.clone(),
        generation: frame.generation,
    }
}

// ---- the producer ----------------------------------------------------------------------

#[test]
fn the_producer_renders_ahead_on_the_host_beat_and_follows_seeks() {
    let shared = Arc::new(Shared::new());
    shared.set_fs(FS);
    let doc = Arc::new(Mutex::new(DocState::default()));
    doc.lock().unwrap().load(&mini_owb()).expect("load fixture");
    shared.set_n(doc.lock().unwrap().timeline.as_ref().unwrap().n);
    shared.set_transport(true, BPM, 0.0);

    let (ring, mut cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    let mut producer = Producer::new(shared.clone(), ring, doc.clone());

    // Beat 0 → lookahead 3 frames covers frames 0..=3 (starts 0, 0.1, 0.2, 0.3 ≤ 0.3).
    assert_eq!(producer.pump(), 4, "frames 0..=3 pushed at beat 0");
    let (k0, f0) = cons.pop().expect("frame 0");
    assert_eq!(k0, 0, "the ring entry carries the grid index");
    assert_eq!(
        f0.n, N,
        "the producer renders the project's n-sample frames"
    );

    // Beat 0.35 → lookahead up to 0.65 → frames 4, 5, 6 (starts 0.4, 0.5, 0.6).
    shared.set_transport(true, BPM, 0.35);
    assert_eq!(producer.pump(), 3, "frames 4..=6 at beat 0.35");
    assert_eq!(producer.next_k(), 7);
    let mut indices = Vec::new();
    while let Ok((k, _)) = cons.pop() {
        indices.push(k);
    }
    assert_eq!(indices, vec![1, 2, 3, 4, 5, 6]);

    // A seek backwards: the audio side wants frame 2 and bumps the epoch.
    shared.set_want(2);
    shared.bump_epoch();
    shared.set_transport(true, BPM, 0.25);
    assert_eq!(producer.pump(), 4, "re-lined on 2 and rendered 2..=5");
    assert_eq!(producer.next_k(), 6);
    let mut indices = Vec::new();
    while let Ok((k, _)) = cons.pop() {
        indices.push(k);
    }
    assert_eq!(indices, vec![2, 3, 4, 5]);
    assert!(shared.produced.load(Ordering::Relaxed) >= 10);
}

#[test]
fn the_producer_is_idle_while_the_transport_is_stopped() {
    let shared = Arc::new(Shared::new());
    shared.set_fs(FS);
    let doc = Arc::new(Mutex::new(DocState::default()));
    doc.lock().unwrap().load(&mini_owb()).expect("load fixture");
    shared.set_n(N);
    shared.set_transport(false, BPM, 0.0);
    let (ring, _cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    let mut producer = Producer::new(shared.clone(), ring, doc.clone());
    assert_eq!(producer.pump(), 0, "no frames while stopped");
    assert_eq!(shared.produced.load(Ordering::Relaxed), 0);
}

#[test]
fn a_backward_seek_clears_out_of_order_entries_and_recovers() {
    let shared = Arc::new(Shared::new());
    shared.set_fs(FS);
    let doc = Arc::new(Mutex::new(DocState::default()));
    doc.lock().unwrap().load(&mini_owb()).expect("load fixture");
    shared.set_n(N);
    // The host is at beat 0.4 (the audio side is on frame 4): the producer fills 4..7.
    shared.set_transport(true, BPM, 0.4);
    shared.set_want(4);
    let (ring, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    let mut producer = Producer::new(shared.clone(), ring, doc.clone());
    assert_eq!(producer.pump(), 4);
    assert_eq!(producer.next_k(), 8);

    let mut rt = MixRt::new(cons, None);
    rt.set_gains(MixGains::new([1.0, 1.0], [0.0, 0.0]));
    // Seek back to beat 0.2 (frame 2) while the ring only holds 4..7: the jump cannot
    // use them (out of order) and clears them, asking the producer to restart at 2.
    let _ = run(&mut rt, &shared, view(true, 0.2), 0.0, 0.0, 4);
    assert_eq!(
        shared.underruns.load(Ordering::Relaxed),
        1,
        "first jump starves"
    );
    assert_eq!(shared.want(), 2, "the producer is asked for frame 2");

    // The epoch bump re-lines the producer on want = 2: frames 2, 3, 4, 5 arrive in order.
    assert_eq!(producer.pump(), 4, "re-lined on 2 and rendered 2..=5");
    assert_eq!(producer.next_k(), 6);

    // Next block: the jump finds frame 2 in order and plays it.
    let (l, r) = run(&mut rt, &shared, view(true, 0.2), 0.0, 0.0, 4);
    let mut timeline = build_timeline(&mini_owb()).expect("fixture compiles");
    let f2 = timeline
        .engine
        .frame_at(0.25)
        .expect("frame at the middle of frame 2");
    for i in 0..4 {
        assert_eq!(l[i], f2.xy[2 * i], "frame 2, sample {i}");
        assert_eq!(r[i], f2.xy[2 * i + 1]);
    }
    assert_eq!(
        shared.underruns.load(Ordering::Relaxed),
        1,
        "recovered without a new underrun"
    );
    assert_eq!(shared.want(), 3, "asking for frame 3 next");
}

// ---- MIDI CC → gain ---------------------------------------------------------------------

#[test]
fn cc_20_to_23_drive_the_four_gains() {
    assert_eq!(cc::cc_index(cc::CC_SHAPE_X), Some(0));
    assert_eq!(cc::cc_index(cc::CC_SHAPE_Y), Some(1));
    assert_eq!(cc::cc_index(cc::CC_MUSIC_L), Some(2));
    assert_eq!(cc::cc_index(cc::CC_MUSIC_R), Some(3));
    assert_eq!(
        (
            cc::CC_SHAPE_X,
            cc::CC_SHAPE_Y,
            cc::CC_MUSIC_L,
            cc::CC_MUSIC_R
        ),
        (20, 21, 22, 23)
    );
    assert_eq!(cc::cc_index(0), None);
    assert_eq!(
        cc::cc_index(74),
        None,
        "an unmapped controller is left alone"
    );

    assert_eq!(cc::cc_gain(0), 0.0);
    assert_eq!(cc::cc_gain(127), cc::CC_GAIN_MAX);
    assert!((cc::cc_gain(64) - 64.0 / 127.0 * 2.0).abs() < 1e-7);
    assert_eq!(cc::cc_gain(200), cc::CC_GAIN_MAX, "values above 127 clamp");

    let mut overrides = [None; 4];
    assert!(cc::apply_cc(&mut overrides, 22, 127));
    assert_eq!(overrides, [None, None, Some(2.0), None]);
    assert!(
        !cc::apply_cc(&mut overrides, 7, 100),
        "CC 7 (channel volume) is not a mixer CC"
    );
    assert_eq!(overrides, [None, None, Some(2.0), None]);

    let params = MixGains::new([1.0, 1.0], [1.0, 1.0]);
    let gains = cc::gains_with_overrides(params, &overrides);
    assert_eq!(
        gains.shape,
        [1.0, 1.0],
        "no CC on the shape: the params apply"
    );
    assert_eq!(gains.music, [2.0, 1.0], "music left follows CC 22");

    // A CC of 0 silences only its channel.
    let mut zero = [None; 4];
    cc::apply_cc(&mut zero, 20, 0);
    let gains = cc::gains_with_overrides(params, &zero);
    assert_eq!(gains.shape, [0.0, 1.0]);
    assert_eq!(gains.music, [1.0, 1.0]);
}

#[test]
fn host_cc_values_scale_to_the_seven_bit_range() {
    assert_eq!(cc::unit_to_u7(0.0), 0);
    assert_eq!(cc::unit_to_u7(1.0), 127);
    assert_eq!(cc::unit_to_u7(0.5), 64);
    assert_eq!(cc::unit_to_u7(2.0), 127, "over-range clamps");
    assert_eq!(cc::unit_to_u7(-1.0), 0);
    assert_eq!(cc::unit_to_u7(f32::NAN), 0, "NaN reads as 0");
}

// ---- the post-mix preview --------------------------------------------------------------

/// Process 4 samples through a default plugin (one frame in its ring, the music input
/// constant 0.5) with the given gains and return the preview raster after one step.
fn preview_after(shape_gain: f32, music_gain: f32) -> Vec<u8> {
    let mut plug = OwbMixPlug::default();
    {
        let mut slot = plug.pending_ring.lock().unwrap();
        let mut ring = slot.take().expect("the pending ring producer");
        ring.push((0, test_frame(0))).unwrap();
    }
    // The audio side is driven directly (the host-param read lives in `Plugin::process`).
    plug.rt.set_ramp_len(0);
    plug.rt.set_gains(MixGains::new(
        [shape_gain, shape_gain],
        [music_gain, music_gain],
    ));
    plug.shared.set_n(N);
    let mut l = vec![0.5f32; 4];
    let mut r = vec![0.5f32; 4];
    let view = BlockView {
        playing: true,
        bpm: BPM,
        pos_beats: 0.0,
        fs: FS,
    };
    plug.rt.process(
        &mut [&mut l[..], &mut r[..]],
        &view,
        &plug.shared,
        &mut |_| None,
    );

    let mut preview = MixPreview::new(PreviewSettings {
        raster: 32,
        fps: 30.0,
    })
    .expect("32x32 preview");
    assert_eq!(
        preview.step(&plug),
        8,
        "4 post-mix pairs drawn from the tap"
    );
    preview.frame_rgb().to_vec()
}

#[test]
fn the_preview_draws_the_post_mix_signal_not_the_shape() {
    let music_only = preview_after(0.0, 1.0);
    // (0.5, 0.5) at raster 32: col = round(0.75·31) = 23, row = round(0.25·31) = 8;
    // four hits of the trace colour (32, 96, 64), saturating.
    let px = (8 * 32 + 23) * 3;
    assert_eq!(
        &music_only[px..px + 3],
        &[128, 255, 255],
        "the music landed on its pixel"
    );
    assert_eq!(music_only.len(), 32 * 32 * 3);

    let shape_only = preview_after(1.0, 0.0);
    assert_ne!(
        shape_only, music_only,
        "the preview follows the mix, not the shape alone"
    );
    // With the shape gain at 8 (the fixture's tiny deflection reaches the 32-px grid),
    // both signals land: a raster unlike either alone.
    let both = preview_after(8.0, 1.0);
    assert_ne!(both, shape_only);
    assert_ne!(both, music_only);
}

#[test]
fn the_preview_validates_its_settings_and_clears_to_background() {
    assert!(MixPreview::new(PreviewSettings {
        raster: 16,
        fps: 30.0
    })
    .is_err());
    assert!(MixPreview::new(PreviewSettings {
        raster: 32,
        fps: f64::NAN
    })
    .is_err());
    let mut preview = MixPreview::new(PreviewSettings {
        raster: 32,
        fps: 30.0,
    })
    .unwrap();
    preview.draw(&[0.0, 0.0, f32::NAN, 0.0]);
    assert_ne!(preview.frame_rgb(), &vec![0u8; 32 * 32 * 3][..]);
    preview.clear();
    assert_eq!(preview.frame_rgb(), &vec![0u8; 32 * 32 * 3][..]);
    preview
        .set_settings(PreviewSettings {
            raster: 64,
            fps: 60.0,
        })
        .unwrap();
    assert_eq!(preview.frame_rgb().len(), 64 * 64 * 3);
    assert_eq!(preview.settings().raster, 64);
}

// ---- document + state ------------------------------------------------------------------

#[test]
fn load_publishes_the_document_layout_and_state_round_trips() {
    let shared = Arc::new(Shared::new());
    let doc = Arc::new(Mutex::new(DocState::default()));
    let params = MixParams::new(doc.clone(), shared.clone());

    params.load_owb(&mini_owb()).expect("the fixture loads");
    assert_eq!(shared.n(), N, "n is published for the audio side");
    assert!(
        (shared.bpm() - BPM).abs() < 1e-9,
        "the project tempo is the fallback"
    );

    let fields = params.serialize_state();
    assert!(fields.contains_key(STATE_OWB_KEY));

    let shared2 = Arc::new(Shared::new());
    let doc2 = Arc::new(Mutex::new(DocState::default()));
    let params2 = MixParams::new(doc2.clone(), shared2.clone());
    params2.deserialize_state(&fields).expect("state restores");
    assert!(doc2.lock().unwrap().timeline.is_some());
    assert_eq!(shared2.n(), N);

    // A malformed document is refused and the previous one stays.
    let mut bad = fields.clone();
    bad.insert(STATE_OWB_KEY.to_string(), "{ not a project".to_string());
    let err = params2
        .deserialize_state(&bad)
        .expect_err("garbage must fail");
    assert!(!err.is_empty());
    assert!(
        doc2.lock().unwrap().timeline.is_some(),
        "the previous document is kept"
    );
    assert_eq!(shared2.n(), N, "the layout is untouched");
}

#[test]
fn the_mix_plugin_defaults_have_two_inputs_two_outputs_and_the_documented_params() {
    let plug = OwbMixPlug::default();
    let layouts = <OwbMixPlug as Plugin>::AUDIO_IO_LAYOUTS;
    assert_eq!(layouts.len(), 1);
    assert_eq!(
        layouts[0].main_input_channels,
        NonZeroU32::new(2),
        "one stereo input"
    );
    assert_eq!(
        layouts[0].main_output_channels,
        NonZeroU32::new(2),
        "one stereo output"
    );

    let params = plug.params();
    let map: Vec<String> = params
        .param_map()
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    assert_eq!(map, MIX_PARAM_IDS.to_vec());
    assert_eq!(
        MIX_PARAM_IDS,
        ["mix.shape_x", "mix.shape_y", "mix.music_l", "mix.music_r"]
    );
    assert_eq!(<OwbMixPlug as ClapPlugin>::CLAP_ID, "com.owb.owb-mix");
}

#[test]
fn load_owb_refuses_garbage_and_keeps_the_previous_document() {
    let plug = OwbMixPlug::default();
    plug.load_owb(&mini_owb()).expect("the fixture loads");
    assert!(plug.load_owb("{ broken").is_err());
    let guard = plug.params.doc.lock().unwrap();
    assert!(guard.timeline.is_some(), "the previous document is kept");
    assert!(guard.error.is_some(), "the refusal is recorded");
}

#[test]
fn resolve_bpm_and_fs_prefer_the_host_and_fall_back_sanely() {
    assert_eq!(resolve_bpm(Some(90.0), 120.0), 90.0);
    assert_eq!(resolve_bpm(None, 110.0), 110.0);
    assert_eq!(resolve_bpm(Some(0.0), 110.0), 110.0);
    assert_eq!(resolve_bpm(Some(f64::NAN), 0.0), FALLBACK_BPM);
    assert_eq!(resolve_bpm(Some(1e9), -1.0), FALLBACK_BPM);

    assert_eq!(resolve_fs(44_100.0, 48_000.0), 44_100.0);
    assert_eq!(resolve_fs(0.0, 48_000.0), 48_000.0);
    assert_eq!(resolve_fs(f64::NAN, f64::NAN), FALLBACK_FS);
}

// ---- render on a ring miss: the determinism of an offline bounce ------------------------

/// The timeline's frame for grid index `k`, as the plugin's frame source computes it.
fn centred(timeline: &mut Timeline, k: u64) -> Frame {
    timeline
        .engine
        .frame_at(crate::rt::grid_beat(k, N, FS, BPM))
        .expect("the fixture renders")
}

/// The offline rule, one frame at a time: `frame_at((k + 0.5) · bpf)`.
fn centred_frames(timeline: &mut Timeline, count: u64) -> Vec<Frame> {
    (0..count).map(|k| centred(timeline, k)).collect()
}

/// Drive the mixer with an EMPTY ring — every frame is a miss — in blocks of `block`
/// samples, host `pos_beats` derived from the sample offset exactly as a DAW reports it.
/// Every output sample must be the offline rule: `shape·gs + bed·gm` of
/// `frame_at((k + 0.5)·bpf)`.
fn assert_render_on_miss_matches_the_offline_rule(block: usize) {
    let mut timeline = build_timeline(&mini_owb()).expect("the fixture compiles");
    let frames = centred_frames(&mut timeline, 4);
    let (_prod, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
    let shared = shared_with_layout();
    let mut rt = MixRt::new(cons, None);
    rt.set_gains(MixGains::new([0.7, 0.7], [0.5, 0.5]));

    let total = 3 * N as usize;
    let bed: Vec<f32> = (0..total).map(|i| 0.3 * (i as f32 * 0.017).sin()).collect();
    let mut render = |k: u64| {
        timeline
            .engine
            .frame_at(crate::rt::grid_beat(k, N, FS, BPM))
            .ok()
    };
    let mut offset = 0usize;
    while offset < total {
        let len = block.min(total - offset);
        let mut l: Vec<f32> = bed[offset..offset + len].to_vec();
        let mut r: Vec<f32> = bed[offset..offset + len].to_vec();
        let beat = offset as f64 / FS * (BPM / 60.0);
        rt.process(
            &mut [&mut l[..], &mut r[..]],
            &view(true, beat),
            &shared,
            &mut render,
        );
        for i in 0..len {
            let s = offset + i;
            let k = s / N as usize;
            let j = s % N as usize;
            let want_l = frames[k].xy[2 * j] * 0.7 + bed[s] * 0.5;
            let want_r = frames[k].xy[2 * j + 1] * 0.7 + bed[s] * 0.5;
            assert!(
                (l[i] - want_l).abs() < 1e-5,
                "block {block}, X at sample {s} (frame {k}, sample {j}): {} != {want_l}",
                l[i]
            );
            assert!(
                (r[i] - want_r).abs() < 1e-5,
                "block {block}, Y at sample {s}: {} != {want_r}",
                r[i]
            );
        }
        offset += len;
    }
    assert_eq!(
        shared.underruns.load(Ordering::Relaxed),
        0,
        "a frame rendered on the miss is not an underrun"
    );
}

#[test]
fn a_missed_frame_is_rendered_at_the_frame_centre_not_repeated() {
    // 128 samples (the offline-rule test's block) and 1024 (the qtractor block: a frame
    // boundary falls mid-block, so both the block-start `jump` and the in-block `advance`
    // take the miss path).
    for block in [128usize, 1024] {
        assert_render_on_miss_matches_the_offline_rule(block);
    }
}

#[test]
fn the_frame_source_does_not_change_the_output() {
    // The same drive twice: ring filled by the producer's rule (pops, no render) vs empty
    // ring (a render on every miss). Per-sample bit-identical.
    let gains = MixGains::new([0.7, 0.7], [0.5, 0.5]);
    let total = 2 * N as usize;
    let bed: Vec<f32> = (0..total).map(|i| 0.3 * (i as f32 * 0.017).sin()).collect();
    let mut timeline = build_timeline(&mini_owb()).expect("the fixture compiles");

    let drive = |ring_filled: bool, timeline: &mut Timeline| -> Vec<u32> {
        let (mut prod, cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
        if ring_filled {
            for k in 0..4u64 {
                prod.push((k, centred(timeline, k))).unwrap();
            }
        }
        let shared = shared_with_layout();
        let mut rt = MixRt::new(cons, None);
        rt.set_gains(gains);
        let mut render = |k: u64| {
            timeline
                .engine
                .frame_at(crate::rt::grid_beat(k, N, FS, BPM))
                .ok()
        };
        let mut bits = Vec::new();
        let mut offset = 0usize;
        while offset < total {
            let len = 1024.min(total - offset);
            let mut l: Vec<f32> = bed[offset..offset + len].to_vec();
            let mut r: Vec<f32> = bed[offset..offset + len].to_vec();
            let beat = offset as f64 / FS * (BPM / 60.0);
            rt.process(
                &mut [&mut l[..], &mut r[..]],
                &view(true, beat),
                &shared,
                &mut render,
            );
            bits.extend(l.iter().map(|v| v.to_bits()));
            bits.extend(r.iter().map(|v| v.to_bits()));
            offset += len;
        }
        bits
    };

    let ring = drive(true, &mut timeline);
    let rendered = drive(false, &mut timeline);
    assert_eq!(ring.len(), rendered.len());
    assert_eq!(
        ring, rendered,
        "the frame source (ring vs inline render) changed the output"
    );
}

#[test]
fn grid_beat_is_the_offline_render_beat() {
    for k in [0u64, 1, 7, 120, 239] {
        // The fixture: n 2400 @ 48 kHz, 120 bpm → bpf = 0.1 beat.
        assert_eq!(crate::rt::grid_beat(k, N, FS, BPM), (k as f64 + 0.5) * BPF);
        // The `owb project render` fixture: n 1600 @ 96 kHz, 120 bpm → bpf = 1/30 beat.
        let want = (k as f64 + 0.5) / 30.0;
        assert!((crate::rt::grid_beat(k, 1600, 96_000.0, 120.0) - want).abs() < 1e-12);
    }
}

#[test]
fn a_timeline_with_unsorted_oscillations_matches_the_sorted_one() {
    // The same project with the oscillation list in cue order vs reversed must render
    // the same frames — the cue→oscillation map is by name, and the cross-cue morph used
    // to resolve it twice (wrong side, or a panic when the oscillation count exceeds the
    // cue count). Exercises the producer's own `frame_at` path through `build_timeline`.
    let build = |reverse: bool| -> String {
        let mut p = Project::new("morph-order");
        p.bpm = BPM;
        let mut oscs = vec![
            Oscillation::new("a", graph("A", f64::from(N))),
            Oscillation::new("b", graph("B", f64::from(N))),
        ];
        if reverse {
            oscs.reverse();
        }
        p.oscillations = oscs;
        p.cues = vec![
            Cue {
                oscillation: "a".into(),
                scene: None,
                length_beats: 4.0,
                transition: Transition::cut(),
            },
            Cue {
                oscillation: "b".into(),
                scene: None,
                length_beats: 4.0,
                transition: Transition {
                    kind: TransitionKind::Morph,
                    beats: 4.0,
                    ease: Ease::Linear,
                },
            },
        ];
        to_project_json(&p).expect("the fixture serialises")
    };
    let mut sorted = build_timeline(&build(false)).expect("the timeline compiles");
    let mut reversed = build_timeline(&build(true)).expect("the timeline compiles");
    for k in [0u64, 39, 45, 60, 70, 79] {
        let beat = crate::rt::grid_beat(k, N, FS, BPM);
        let a = sorted.engine.frame_at(beat).expect("sorted frame");
        let b = reversed.engine.frame_at(beat).expect("reversed frame");
        assert_eq!(
            a.xy, b.xy,
            "beat {beat}: the oscillation list order changed the frame"
        );
    }
}
