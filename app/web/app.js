/* Oscilloscope Workbench GUI — front-end controller.
   No framework, no build step: Tauri static frontend + vanilla canvas. */

(() => {
  'use strict';

  const $ = (sel, root = document) => root.querySelector(sel);
  const $$ = (sel, root = document) => Array.from(root.querySelectorAll(sel));

  // Assigning `textContent` a string that is already there still dirties the
  // node and costs a style recalc + paint of its subtree (issue #47: 513
  // recalcs / 244 layouts over 4 s of playback). Reading `textContent` does
  // not touch layout, so compare first and only write on change. The strings
  // written are byte-identical to before — this is a write guard, not a
  // formatting change.
  const setText = (sel, v) => {
    const el = $(sel);
    if (!el) return;
    const s = String(v);
    if (el.textContent !== s) el.textContent = s;
  };

  const TAURI = window.__TAURI__;
  const invokeRaw = TAURI && TAURI.core && TAURI.core.invoke;
  async function invoke(cmd, args) {
    if (!invokeRaw) throw new Error('Tauri bridge unavailable — run inside the desktop app');
    return invokeRaw(cmd, args);
  }

  // ── preview frame payload ───────────────────────────────────────────
  // Preview frames arrive on the Tauri channel `preview_start` was handed:
  // `[u32 LE header_len][header JSON, UTF-8][RGBA8 pixels]` (see `preview.rs`).
  // Tauri hands a raw body to the channel callback as an ArrayBuffer, so the pixels
  // never pass through base64. The header is decoded here; the pixel buffer is
  // transferred to `preview-worker.js` untouched.
  const META_DECODER = new TextDecoder('utf-8');

  // Sub-millisecond epoch clock for the transport readout: `performance.now()` added to the
  // page's time origin (falls back to `Date.now()` when the origin is missing). The preview
  // thread stamps `header.sentAtMs` with the process clock, so the difference is that
  // frame's send→receive transport (issue #50).
  function epochNowMs(perfNow) {
    const origin = Number(performance.timeOrigin);
    return Number.isFinite(origin) && origin > 0 ? origin + perfNow : Date.now();
  }

  // Send→receive transport (ms) of one frame: the thread's header stamp → this channel
  // callback entering. `NaN` when the header carries no stamp (an older sender or a mock)
  // or the difference is outside a sane window (a clock step between process and page).
  function headerTransportMs(header, epochNow) {
    const sent = Number(header && header.sentAtMs);
    if (!Number.isFinite(sent) || sent <= 0) return NaN;
    const dt = epochNow - sent;
    return dt >= -5 && dt < 5000 ? Math.max(0, dt) : NaN;
  }

  // ───────────────────────── preview transport ─────────────────────────
  // The Rust preview thread renders the visible surface and pushes RGBA8 frames
  // over a Tauri Channel (`[u32 LE header_len][header JSON][RGBA8]`, see
  // preview.rs). This page never polls for frames: it hands each payload to the
  // draw worker (zero-copy ArrayBuffer transfer), acknowledges it so the thread
  // releases it from its in-flight window (up to 3 frames while playing, one while
  // paused), and touches the DOM only on paused/on-demand frames so live playback
  // costs zero layouts.
  const pv = {
    gen: 0,              // bumps on every preview_start; stale channel messages drop
    active: false,
    surface: null,       // 'rack' | 'project' currently previewed
    channel: null,
    snapshot: null,      // last snapshot handed to preview_start / preview_update
    pendingSnapshot: null,
    flushRaf: 0,
    worker: null,
    noWorker: false,
    registered: new Set(),
    stageActive: false,
    pending: null,       // fallback (main-thread) undrawn frame
    drawRaf: 0,
    framesRx: 0,
    framesDrawn: 0,
    lastHeader: null,
    lastRxAt: 0,
    periods: [],
    periodMs: 0,
    lastHandleMs: 0,     // JS handling inside the channel callback (parse + ack + hand-off)
    lastTransportMs: NaN, // send→receive of the last frame, from the header's sentAtMs
    lastDrawMs: 0,
    sentFastSeek: false,
  };

  // ───────────────────────────── state ─────────────────────────────
  const state = {
    booted: false,
    bootInfo: null,
    sourceMode: 'text',
    text: 'OWB',
    filePath: '',
    fileExt: '',
    // Rack mixer document state: channel B source/path/device and the monitor mute.
    // The four numeric mixer ids (`mix.gain_a`, `mix.gain_b`, `mix.xfade`, `mix.law`)
    // live in `paramValues` like every other registry value.
    mix: { source: 'none', path: '', device: '', mute: false },
    // Audio input devices from `audio_inputs` (the mixer STREAM source picker). Empty on
    // a host with no capture device — the STREAM tab and row stay hidden then.
    mixInputs: [],
    mixInputsLoaded: false,
    mixInputsError: null,
    // MIDI CC bindings of the open document (`Oscillation.cc_bindings`): `{ cc, param_id }`
    // with `cc` 0..127 and a signal-class registry id. The backend CC runtime mirrors
    // this list (`midi_bindings`); echo frames drive the bound knobs' arcs.
    ccBindings: [],
    // Audio-tap modulators of the open document (`Oscillation.tap_modulators`: `{ target,
    // feature, amount, offset }`). The Rack's channel-B music input latches them once per
    // tap frame onto the registry (`Layer::Track`) in the play thread; the document list
    // rides in the `.osc` and in `rack_graph`'s request.
    tapModulators: [],
    // Registry-backed render state: `paramValues` mirrors the backend parameter store
    // (seeded from `get_params()` at boot, updated by `set_param` / `reset_params`
    // replies). The Rack graph is built by the backend from these values; JS keeps no
    // parameter ranges/defaults or transform mirrors of its own.
    paramValues: {},
    rackGraph: '',      // last graph JSON string from `rack_graph`
    rackGraphObj: null, // parsed `rackGraph`
    rackKey: '',        // JSON key of the Rack graph request the graph was built for
    rackDirty: true,    // force the next `refreshRackGraph()` to rebuild
    rackError: null,    // last `rack_graph` failure message; cleared by a matching success
    // SEQ ↔ Rack binding: the oscillation the Rack is editing (`{ name, dirty }`), set
    // when the Rack adopts the SEQ-selected cue's oscillation and written back on SEQ.
    rackOsc: null,
    // The parts of the loaded document no registry param carries: `OscLook.slow_tau_ms`
    // (the Rack has no knob for it) and whether the document had an `Oscillation.mix` block
    // at all. Captured when the Rack adopts an oscillation (`bindRackToSeqOsc`, `openOsc`)
    // and reset when it becomes a fresh instrument, so `buildOscillation` writes them back
    // instead of defaulting them at write time.
    rackOrigin: { slowTauMs: null, hasMix: false, mixKey: null },
    rackUiError: null,  // { msg, panel } currently shown as a red chip on a Rack panel head
    // Static Rack graph for the preview transport (motion preset off; the engine
    // applies the motion tracks per frame from the request's motion fields).
    previewGraph: '',
    previewGraphKey: '',
    previewGraphError: null,
    motion: { loop: 120 },
    // Custom motion tracks of the Rack's oscillation (`MotionSpec.tracks`, the `custom`
    // preset's own bundle). The Motion Tracks sheet edits this list; a non-custom preset
    // ignores it and expands its own bundle in the backend.
    motionTracks: [],
    loop: true,          // Rack transport loop (L / LOOP key)
    registryCounts: { signal: 0, screen: 0 },
    // Derived from the registry params (`look.kind`, `profile.kind`, `render.raster`,
    // `render.preview_fps`) by `syncStaticControl`; the backend store is the one source
    // of truth (C4/C5/J6/J7).
    preview: { profile: 'ideal-dc', look: 'scope', res: 512, playFps: 10 },
    tube: null,
    frame: 0,
    playing: false,
    // Audible Rack play thread (`rack_play_*`): `running` is the thread, `status` its
    // last polled snapshot, `error` a refused start (the preview keeps running and the
    // audio line says `preview only — <error>`). The frame counter follows the thread.
    rackPlay: {
      running: false,
      status: null,
      error: null,
      deviceLabel: 'default output',
      gen: 0,
      timer: 0,
      muted: false,
    },
    customGraph: null, // parsed object when loaded/applied JSON owns the graph
    profileLog: false,
    perf: {
      handleMs: 0, transportMs: NaN, applyMs: 0, decodeMs: 0, drawMs: 0, liveFps: 0,
      pipelineKey: '', pending: [], flushTimer: null, uiTick: 0,
    },
    projectPath: null,
    projectName: 'untitled.owbproj',
    lastResp: null,
    // Last response drawn on the scope, preview meta included: the status strip
    // readouts follow this while playing (J9); `lastResp` stays the full paused payload
    // for debug/export consumers.
    lastShown: null,
    // Cached raw-preview draw buffers (issue #29): one ImageData + Uint32Array per
    // preview size, reused every frame. `{ w, h, imageData, out32 }` or null.
    raw: null,
    busy: false,
    queued: false,
    lastError: null,
    logs: [],
    view: 'split',
    // ── project workbench (#30): a second screen over an opened `.owb` ──
    workbench: false,
    // ── Stage surface: full-bleed output over the current surface ──
    stage: {
      active: false,
      prev: 'show',       // surface restored on exit ('show' | 'rack')
      hudOn: true,        // H toggles; any key brings it back
      lastInput: 0,       // performance.now() of the last key/pointer motion
      raf: 0,
      frameTimes: [],     // arrival timestamps of drawn stage frames (1 s window)
      fps: 0,
      fullscreen: false,  // OS window fullscreen (set_fullscreen; WebView API fallback)
    },
    project: {
      doc: null,
      triggers: [],   // editable copies of the document's trigger rows
      cueLengthBeats: [], // editable cue lengths in cue order (sent as `cueLengthBeats`)
      beat: 0,
      cue: 0,
      bpm: 120,
      looping: false,
      playing: false,
      timer: null,
      tickAt: 0,
      busy: false,
      queued: false,
      queuedReset: false,
      dirty: false,
      meta: null,
      ipcMs: 0,
      applyMs: 0,
      // Show scene overrides: cue index -> { exposure, bloom, halo, persistence }.
      // Screen-class look edits only the preview; they ride on `project_render`'s
      // exposure/bloom/halo/persistence override fields for a cue with no scene.
      sceneOverrides: {},
      sceneUiCue: -1, // cue index the scene form currently shows (refresh guard)
      metaCue: -1,    // cue index the readouts were last refreshed for
      // SEQ deck state: nine-module page, selected module, trigger-doc cache key and
      // ruler cache key (rebuild only when their document data changes).
      page: 0,
      selCue: -1,
      triggersKey: '',
      rulerKey: '',
      // Transient success/status message on the SEQ status strip (returns to the
      // canonical READY line after a short hold).
      statusFlash: '',
      statusFlashTimer: 0,
      // SEQ deck thumbnails (#22): fingerprint -> { url, beat, width } cache, the pump
      // timer and the one-request-at-a-time flag.
      thumbs: new Map(),
      thumbTimer: 0,
      thumbBusy: false,
      // ── live playback (#31): the backend transport snapshot, polled ──
      live: null,       // last live_status reply; kept after Stop so the strip shows the final snapshot (#110)
      liveTimer: null,  // poll timer
      liveFrames: -1,   // last frame counter that was drawn
      liveGen: 0,       // bumps on every start/stop; replies from an older run are dropped
      livePorts: [],
      liveDevices: [],
      // ── control recording + jack bay (#24): the bay's arm, the take the recorder
      // published on disarm (empty until then) ──
      trigArm: false,
      // The bay's live-run state the DOM was last rendered for (#69): arm-then-live
      // must re-render the scene jacks once the transport starts (and back on stop).
      bayLive: false,
      take: [],
    },
  };

  // App-wide settings persisted by the backend (`get_settings` / `save_settings`).
  const DEFAULT_SETTINGS = { audioOutputDevice: null, midiInEnabled: false, midiInPort: null, previewRes: 512, previewFps: 10, replayTailFrames: 96, replaySettleMs: 300, videoOut: false, videoOutName: 'OWB Stage' };
  let appSettings = { ...DEFAULT_SETTINGS };

  const IMPORT_KINDS = {
    svg: ['import-svg', 'SVG'],
    dxf: ['import-dxf', 'DXF'],
    gcode: ['import-gcode', 'GCODE'],
    nc: ['import-gcode', 'GCODE'],
    stl: ['import-mesh', 'STL'],
    obj: ['import-mesh', 'OBJ'],
    glb: ['import-mesh', 'GLB'],
    png: ['import-raster', 'PNG'],
    jpg: ['import-raster', 'JPG'],
    jpeg: ['import-raster', 'JPG'],
    csv: ['import-csv', 'CSV'],
  };

  // The GUI's frame budget: what `RenderRequest.samples` keeps when the registry's
  // `scan.samples` is 0 ("take the budget from the frame context", owb-graph's scan
  // module). It is not a parameter default — the registry owns those.
  const FRAME_BUDGET = 1600;

  // ────────────────────── registry-driven Rack ──────────────────────
  // The Rack does not carry parameter ranges or defaults: `param_registry()` is the
  // table and `get_params()` / `set_param()` are the values. The visible plate
  // markup names the registry ids per group; every control is built from the spec.

  // The screen class is preview only (never in the audio) and not part of the
  // instrument, so its groups live in the ⚙ Settings dialog, not the Rack column.
  const SCREEN_LAYOUT = [
    {
      title: 'Look',
      ids: ['look.exposure', 'look.bloom', 'look.halo', 'look.persistence'],
    },
  ];

  // `▸ Advanced` registry rows: scan-class blanking lives beside the screen-class Look rows.
  const RACK_ADVANCED_SCREEN_IDS = ['scan.blanking'];

  // Registry id → stable control id used by the harness and perf scripts. New
  // rows get a generated `param-<id>` id. The output id is `v` + the suffix.
  const PARAM_DOM_ID = {
    'fit.margin': 'pMargin',
    'xform.rz': 'pRot',
    'xform.sx': 'pScale',
    'xform.sy': 'pScaleY',
    'xform.tx': 'pTx',
    'xform.ty': 'pTy',
    'scan.samples': 'pSamples',
    'scan.order': 'pOrder',
    'scan.blank_samples': 'pBlankN',
    'scan.budget': 'pAlloc',
    'scan.blanking': 'pBlank',
    'motion.preset': 'motionPreset',
    'motion.amp': 'pAnimAmt',
    'motion.loop': 'pLoop',
    'look.exposure': 'pExposure',
    'look.bloom': 'pBloom',
    'look.halo': 'pHalo',
    'look.persistence': 'pPersist',
  };

  // Short Rack labels where the registry label is the long-form spec name.
  const RACK_LABELS = {
    'xform.rz': 'Rotate',
    'xform.tx': 'Offset X',
    'xform.ty': 'Offset Y',
    'motion.preset': 'Preset',
    'motion.amp': 'Amount',
    'motion.loop': 'Loop',
    'scan.budget': 'Budget',
    'scan.blanking': 'Blanking',
  };

  const paramSpecs = new Map();      // registry id -> ParamView
  const paramControls = new Map();   // registry id -> [{ spec, el, out }]
  const paramSeq = new Map();        // registry id -> last write sequence

  let renderTimer = null;
  let renderMicrotask = false;
  let lastRenderAt = 0;
  let bootPromise = null;
  // Edit classes and the paused replay policy: signal edits use `fastSeek` while
  // the control is moving or a CC arrives, then run one exact replay after 300 ms
  // idle (and on Space-stop / before any PNG export). Look and tube edits never use
  // the fast path; the engine recomposites look edits in place.
  const editState = {
    fastSeekWanted: false, // a moving signal edit wants fast-seek frames
    exactPending: false,   // an exact (fastSeek = false) replay has been asked for
    exactSentAt: 0,        // when that exact snapshot was handed to the preview thread
    exactTimer: 0,         // 300 ms idle timer -> exact replay
    fastSeekShown: false,  // a fast-seek frame is on screen and exact has not run
    knobDrag: new Set(),   // registry ids whose knob pointer is down
    knobMoved: new Set(),  // ids whose current pointer drag emitted at least one input
  };
  // Plate widgets (built by buildRackShell / buildRackControls).
  const rackUi = {
    lcd: null,
    status: null,
    crt: null,
    rocker: null,
    sourceRocker: null,
    mixSource: null,
    loopKey: null,
    muteKey: null,
    resetKey: null,
    seekTag: null,
    lcdIdle: true,
    lcdIdleTimer: 0,
    lastFlow: 'source',
    lastNote: null,
    noteTimer: 0,
  };
  // SEQ deck widgets (built by buildSeqShell / buildSeqControls).
  const seqUi = {
    built: false,
    lcd: null,
    status: null,
    crt: null,
    rocker: null,
    kindSw: null,
    easeSw: null,
    beatsKnob: null,
    lenKnob: null,
    bpmKnob: null,
    loopKey: null,
    quantKey: null,
    sceneKnobs: {},
    lookKnobs: {},
    lcdIdle: true,
    lcdIdleTimer: 0,
  };
  // Cue-field writes: coalesced per animation frame, serialized one `project_save`
  // batch in flight, so a knob drag never races a second write to the same `.owb`.
  const seqEdits = {
    pending: new Map(), // key -> { build, opts }
    raf: 0,
    inflight: false,
    gen: 0,
  };
  const SEQ_CUE_PAGE = 9;
  const SEQ_KINDS = ['cut', 'blend', 'morph'];
  const SEQ_EASES = ['linear', 'in', 'out', 'in_out'];
  const SEQ_LOOK_CAPTION = 'SCREEN · PREVIEW ONLY · NEVER IN THE AUDIO';
  const plateControls = new Map(); // registry id -> { spec, kind, handle }
  const paramWriteQueue = new Map(); // registry id -> { spec, raw, opts } (one flush / rAF)
  let paramFlushRaf = 0;
  // MIDI CC control (right-click learn + echo-driven knobs). `learn` is the armed
  // target while the value slot shows `LEARN …`; the backend MIDI input completes the
  // binding on the next control change and reports it through `midi_learn_status`.
  const ccUi = {
    learn: null,      // { id, spec } while a learn is armed
    poll: 0,          // learn-status poll timer
    learnSeq: 0,      // bumps on arm/cancel so a stale reply is dropped
    echo: {},         // id -> last echoed value (echo frames only carry changes)
    seekTimer: 0,     // clears the MOD · SEEK tag 300 ms after the last echo
    bindingsOpen: false,
  };
  // Rack Reset request in flight (#rackReset disabled while busy).
  let rackResetBusy = false;
  // Shell overlays: the Export menu, the `?` keyboard map and the `D` developer drawer.
  let drawerOpen = false;

  // ───────────────────── edit classes + replay policy ─────────────────────
  // The registry ids split into three edit classes (mirrors `EditClass` in
  // `app/src-tauri/src/params.rs`): `L` screen/look, `T` tube/raster, `S` every
  // signal id. Only a signal edit that is moving (knob drag / MIDI CC) carries
  // `fastSeek`; look/tube edits recomposite exactly, and every moving edit settles
  // on one exact replay after 300 ms idle, on Space-stop and before a PNG export.
  function editClassOf(id) {
    if (id === 'render.raster') return 'T';
    if (id === 'scan.blanking' || id.startsWith('look.') || id.startsWith('render.') || id.startsWith('profile.')) return 'L';
    const spec = paramSpecs.get(id);
    if (spec && spec.class === 'screen') return 'L';
    if (spec && spec.class === 'verb') return 'V';
    return 'S';
  }

  // Replay policy settings (issue #22): the Settings **Replay tail** cap (frames; 0 =
  // exact replay only — the fast-seek path is never sent) and the **Exact settle** idle
  // delay (ms) before a moving signal edit's exact frame replaces the fast-seek frame.
  function replayTailFrames() {
    const v = Number(appSettings.replayTailFrames);
    return Number.isFinite(v) ? Math.max(0, Math.min(600, Math.round(v))) : DEFAULT_SETTINGS.replayTailFrames;
  }

  function replaySettleMs() {
    const v = Number(appSettings.replaySettleMs);
    return Number.isFinite(v) ? Math.max(0, Math.min(5000, Math.round(v))) : DEFAULT_SETTINGS.replaySettleMs;
  }

  function clearExactTimer() {
    if (editState.exactTimer) {
      clearTimeout(editState.exactTimer);
      editState.exactTimer = 0;
    }
  }

  function scheduleExactReplay(delay = replaySettleMs()) {
    clearExactTimer();
    editState.exactTimer = setTimeout(() => {
      editState.exactTimer = 0;
      // While the transport runs, keep the fast-seek path: an exact replay from frame 0 is
      // an O(frames) stall in the middle of playback, and the fast-seek drift is bounded
      // (≤ 4 LSB, `issue_46_fast_seek_bound`). Space-stop and export run the exact frame.
      if (state.playing) return;
      editState.fastSeekWanted = false;
      editState.exactPending = true;
      editState.exactSentAt = 0;
      if (state.booted && rackSurfaceVisible()) scheduleRender(0);
    }, delay);
  }

  // Record a registry edit for the replay policy. `moving` is true while a knob is
  // dragged (pointerdown -> pointerup) or when the edit arrived from a CC message.
  function noteParamEdit(id, opts = {}) {
    const cls = editClassOf(id);
    const moving = Boolean(opts.moving);
    if (cls === 'S') {
      clearExactTimer();
      if (moving) {
        editState.fastSeekWanted = true;
        editState.exactPending = false;
        editState.exactSentAt = 0;
        scheduleExactReplay();
      } else {
        editState.fastSeekWanted = false;
        editState.exactPending = true;
        editState.exactSentAt = 0;
        updateRackSeekTag();
      }
    } else {
      // Look/tube edits take the exact path (the engine refreshes L in place).
      clearExactTimer();
      editState.fastSeekWanted = false;
      editState.exactPending = false;
      editState.exactSentAt = 0;
      updateRackSeekTag();
    }
    updateFlowForId(id);
  }

  // End of a knob interaction (pointerup / keyboard commit): if a moving edit is
  // still settling, keep the 300 ms idle timer running toward the exact replay.
  function noteParamCommit(id) {
    editState.knobDrag.delete(id);
    if (editState.fastSeekWanted) scheduleExactReplay();
    // The edit is committed: flush its queued write now instead of waiting for the next
    // animation frame, and never leave a look edit behind the drag's coalescing window.
    const pending = paramWriteQueue.get(id);
    if (pending) {
      paramWriteQueue.delete(id);
      writeParam(pending.spec, pending.raw, pending.opts);
    } else if (renderTimer && TUBE_LOOK_IDS.has(id)) {
      scheduleRender(0);
    }
  }

  // Frame stepping / scrubbing is never a fast-seek edit: one exact frame.
  function noteTransportMove() {
    clearExactTimer();
    editState.fastSeekWanted = false;
    editState.exactPending = true;
    editState.exactSentAt = 0;
    updateRackSeekTag();
  }

  function updateRackSeekTag() {
    const tag = rackUi.seekTag;
    if (!tag) return;
    const show = Boolean(editState.fastSeekShown);
    if (tag.hidden === !show) return;
    tag.hidden = !show;
  }

  // The Rack frame on screen may have been fast-seeked: run one exact replay and
  // wait for it before a PNG export (or any consumer that needs the exact frame).
  async function ensureExactReplay() {
    if (!state.booted) return;
    clearExactTimer();
    editState.fastSeekWanted = false;
    editState.exactPending = true;
    editState.exactSentAt = 0;
    if (activeSurface() !== 'rack' || !sourceChosen()) return;
    let guard = 0;
    while (state.busy && guard++ < 200) await new Promise((resolve) => setTimeout(resolve, 5));
    const startFrames = pv.framesRx;
    await renderNow();
    const deadline = performance.now() + 3000;
    while (pv.framesRx === startFrames && performance.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
  }

  function panelForId(id) {
    if (!id) return null;
    if (String(id).startsWith('source.')) return 'A';
    if (/^(fit|xform|warp|hatch|resample|select|cam)\./.test(id)) return 'B';
    if (String(id).startsWith('motion.')) return 'C';
    if (String(id).startsWith('scan.') && id !== 'scan.blanking') return 'D';
    if (/^(look|render|profile)\./.test(id) || id === 'scan.blanking') return 'E';
    if (String(id).startsWith('mix.')) return 'G';
    return null;
  }

  function panelForError(id, msg) {
    const byId = id ? panelForId(id) : null;
    if (byId) return byId;
    const text = String(msg || '').toLowerCase();
    if (/\bsource\b|import|\.svg|\.dxf|no file|text/.test(text)) return 'A';
    if (/\bscan\b|blank/.test(text)) return 'D';
    if (/look|profile|raster|screen|tube|exposure|bloom|halo|persist/.test(text)) return 'E';
    if (/\bmix\b|music bed|rack: mix/.test(text)) return 'G';
    return 'B';
  }

  // Set or clear the red error chip on one rack panel head (no modal on Rack).
  function setPanelError(panel, on) {
    if (!panel) return;
    const el = document.querySelector(`#rackSurface .rk-panel[data-panel="${panel}"]`);
    if (!el) return;
    el.classList.toggle('is-error', Boolean(on));
    const chip = el.querySelector('[data-chip]');
    if (!chip) return;
    if (on) {
      if (!chip.dataset.orig) chip.dataset.orig = chip.textContent;
      chip.textContent = 'ERROR';
    } else if (chip.dataset.orig) {
      chip.textContent = chip.dataset.orig;
    }
  }

  function updateFlowForId(id) {
    const key = (() => {
      if (!id) return null;
      const s = String(id);
      if (s.startsWith('source.')) return 'source';
      if (s.startsWith('fit.') || s.startsWith('resample.')) return 'fit';
      if (s.startsWith('xform.') || s.startsWith('cam.') || s.startsWith('select.') || s.startsWith('motion.')) return '3d';
      if (s.startsWith('warp.')) return 'warp';
      if (s.startsWith('hatch.')) return 'hatch';
      if (s.startsWith('scan.')) return 'scan';
      if (s.startsWith('mix.')) return 'mixer';
      if (s.startsWith('look.') || s.startsWith('render.') || s.startsWith('profile.')) return 'out';
      return null;
    })();
    updateFlowStep(key);
  }

  function updateFlowStep(key) {
    if (!key || key === rackUi.lastFlow) return;
    const flow = $('#rackFlow');
    if (!flow) return;
    for (const step of $$('.pl-fstep', flow)) {
      const on = step.dataset.flow === key;
      step.classList.toggle('is-on', on);
      const led = step.querySelector('.pl-led');
      if (led) led.classList.toggle('is-on', on);
    }
    rackUi.lastFlow = key;
  }

  // ───────────────────────────── graph source ─────────────────────────────
  function sourceExt(path) {
    const base = path.split(/[\\/]/).pop() || '';
    const i = base.lastIndexOf('.');
    return i >= 0 ? base.slice(i + 1).toLowerCase() : '';
  }

  // Source = Import file without a file chosen yet has nothing to draw: the import node
  // would carry an empty path and every render/play would surface a backend
  // "no file extension" error before the user did anything wrong (issue #91).
  function sourceChosen() {
    if (state.sourceMode === 'file') return Boolean(state.filePath);
    return Boolean(String(state.text || '').trim());
  }

  // The Rack graph is built by the backend from the registry store (`rack_graph`):
  // source (text/file), every registry value, and the frame/motion context.
  function rackGraphRequest() {
    const height = Number(state.paramValues['source.height']);
    let source;
    if (state.sourceMode === 'text') {
      source = {
        kind: 'text',
        text: state.text,
        height: Number.isFinite(height) ? height : 1,
      };
    } else {
      const ext = state.fileExt || sourceExt(state.filePath);
      const info = IMPORT_KINDS[ext];
      source = {
        kind: 'file',
        nodeKind: info ? info[0] : 'import-svg',
        path: state.filePath,
      };
    }
    return {
      source,
      values: { ...state.paramValues },
      frame: state.frame,
      samples: sampleBudget(),
      fs: 96000,
      bpm: 120,
      mix: rackMixBlock(),
      tapModulators: tapModulatorsPayload(),
      // The `custom` preset's own tracks travel with the request (`RackRequest.motion_tracks`);
      // every other preset expands its bundle from `motion.preset` in the backend.
      ...(oscPresetName() === 'custom' ? { motionTracks: state.motionTracks } : {}),
    };
  }

  // The `RackRequest.mix` block (`docs/rack-mixer.md` §7): channel B source, path or
  // device when one is set, and the monitor mute. Absent = none with mute false, so
  // an off mixer serialises as `{ source: "none", mute: false }`.
  function rackMixBlock() {
    const mix = state.mix || {};
    const source = mix.source === 'file' || mix.source === 'stream' ? mix.source : 'none';
    const block = { source, mute: Boolean(mix.mute) };
    if (source === 'file' && mix.path) block.path = mix.path;
    if (source === 'stream' && mix.device) block.device = mix.device;
    return block;
  }

  let rackGraphPending = null;

  // The graph is a pure function of the whole request: source (mode/text/file path/height),
  // every registry value, frame and sample budget. Key on the serialized request so no
  // input can be left out of the memo.
  function rackGraphKey() {
    return JSON.stringify(rackGraphRequest());
  }

  // Rebuild the Rack graph when the request changed (or a rack edit marked it dirty). A
  // loaded/applied custom graph owns the graph instead, so this is a no-op then. On error
  // the previous graph is kept and `state.rackError` holds the message until a matching
  // request succeeds (so a stale render cannot hide it).
  async function refreshRackGraph() {
    if (state.customGraph) return;
    const key = rackGraphKey();
    if (!state.rackDirty && key === state.rackKey) return;
    if (rackGraphPending && rackGraphPending.key === key) {
      await rackGraphPending.promise;
      return;
    }
    const promise = (async () => {
      try {
        const graph = await invoke('rack_graph', { req: rackGraphRequest() });
        // Discard a reply for a key the state has already moved past.
        if (rackGraphKey() !== key) return;
        state.rackGraph = graph;
        state.rackGraphObj = JSON.parse(graph);
        state.rackKey = key;
        state.rackDirty = false;
        state.rackError = null;
      } catch (err) {
        if (rackGraphKey() !== key) return;
        const msg = (err && err.message) || String(err);
        state.rackError = msg;
        state.rackKey = key;
        state.rackDirty = false;
        showError(msg);
        pushLogError(msg);
      }
    })();
    rackGraphPending = { key, promise };
    try {
      await promise;
    } finally {
      if (rackGraphPending && rackGraphPending.promise === promise) rackGraphPending = null;
    }
  }

  function graphString() {
    return state.customGraph ? JSON.stringify(state.customGraph) : (state.rackGraph || '');
  }

  // ───────────────────────────── rendering ─────────────────────────────
  // Which surface currently shows frames: the workbench (Show) or a Show-Stage on
  // top of it, otherwise the Rack.
  function activeSurface() {
    if (state.workbench) return 'project';
    if (state.stage.active && state.stage.prev === 'show') return 'project';
    return 'rack';
  }

  // The Rack's preview graph: the same source and registry values the JSON view uses,
  // with `motion.preset` forced off so the graph is frame-independent — the preview
  // request carries the motion fields and the engine evaluates the tracks per frame
  // (no per-frame graph rebuild, no plan recompile, no simulator replay).
  function previewRackGraphRequest() {
    const base = rackGraphRequest();
    return {
      source: base.source,
      values: { ...base.values, 'motion.preset': 0 },
      frame: 0,
      samples: base.samples,
      fs: 96000,
      bpm: 120,
      mix: base.mix,
      tapModulators: base.tapModulators,
    };
  }

  let previewGraphPending = null;

  async function refreshRackPreviewGraph() {
    if (state.customGraph) return;
    const key = JSON.stringify(previewRackGraphRequest());
    if (state.previewGraph && state.previewGraphKey === key && !state.previewGraphError) return;
    if (previewGraphPending && previewGraphPending.key === key) {
      await previewGraphPending.promise;
      return;
    }
    const promise = (async () => {
      try {
        const graph = await invoke('rack_graph', { req: previewRackGraphRequest() });
        if (JSON.stringify(previewRackGraphRequest()) !== key) return;
        state.previewGraph = graph;
        state.previewGraphKey = key;
        state.previewGraphError = null;
      } catch (err) {
        if (JSON.stringify(previewRackGraphRequest()) !== key) return;
        const msg = (err && err.message) || String(err);
        state.previewGraphError = msg;
        showError(msg);
        pushLogError(msg);
      }
    })();
    previewGraphPending = { key, promise };
    try {
      await promise;
    } finally {
      if (previewGraphPending && previewGraphPending.promise === promise) previewGraphPending = null;
    }
  }

  function debugTraceWanted() {
    const sec = $('#devSecDebug');
    return Boolean(drawerOpen && sec && sec.open);
  }

  function numberOrUndefined(v) {
    const n = Number(v);
    return Number.isFinite(n) ? n : undefined;
  }

  // The Rack's audible play thread is the picture's producer (issue #36): while it runs
  // the preview draws the thread's published post-mix block instead of evaluating the
  // graph a second time. A refused start (custom graph, dead device) leaves the preview
  // on its own graph render, so the flag follows the thread's running state.
  function rackLiveFrames() {
    return Boolean(state.playing && state.rackPlay && state.rackPlay.running);
  }

  // The current preview snapshot for `surface` (see `PreviewRequest` in preview.rs).
  // The nested request is the existing command request shape: `RenderRequest` for the
  // Rack, `ProjectRenderRequest` for the Show timeline.
  function buildPreviewSnapshot(surface, reset = false) {
    const fps = clampPreviewFps(state.preview.playFps || 10);
    const simRes = Math.max(1, Math.round(Number(state.preview.res) || 512));
    const live = surface === 'project' && liveActive();
    const playing = surface === 'rack' ? Boolean(state.playing) : Boolean(wbp().playing);
    const previewRes = (playing || live) ? Math.min(simRes, 256) : simRes;
    const snap = {
      surface,
      fps,
      playing,
      previewRes,
      simRes,
      values: { ...state.paramValues },
      hasB: state.mix.source === 'file' || state.mix.source === 'stream',
      mute: Boolean(state.mix.mute),
      // One frame bus (issue #36): the preview draws the audio thread's published
      // post-mix block — the Rack play thread's while it runs, the live show's while a
      // live run is active — instead of evaluating the graph/document a second time.
      liveFrames: surface === 'rack' ? rackLiveFrames() : liveActive(),
      // LOOP off: the preview thread stops on the last frame instead of wrapping it
      // behind the front end's back (the project surface loops from its document).
      loopPlay: surface === 'rack' ? Boolean(state.loop) : true,
      // Stage video output (issue #28): while the Stage view is up the preview thread
      // also forwards the frame to the NDI sink (a no-op unless the build has the
      // `ndi` feature and the Settings OUTPUT toggle is on).
      stage: Boolean(pv.stageActive),
    };
    if (surface === 'rack') {
      const custom = Boolean(state.customGraph);
      const graph = custom
        ? JSON.stringify(state.customGraph)
        : (state.previewGraph || state.rackGraph || '');
      const req = {
        graph,
        frame: Math.max(0, Math.round(Number(state.frame) || 0)),
        profile: state.preview.profile,
        resolution: simRes,
        look: state.preview.look,
        streamFs: 96000,
        samples: sampleBudget(),
        animate: 'off',
        loopFrames: Math.max(1, Math.round(state.motion.loop)),
        seedParams: custom,
        reset: false,
        debug: false,
        preview: true,
        previewResolution: previewRes,
        // Fast-seek while a signal edit is moving, whether the transport is playing or
        // paused. A playing edit used to fall back to an exact replay from frame 0 on
        // every drag tick (frame × ~2 ms at 512²: a stall of 100–250 ms per tick mid-loop
        // while the audio thread kept playing), so modulating a 3D transform knob during
        // playback froze the preview. The exact frame runs on Space-stop (`stopPlay`) and
        // before an export (`ensureExactReplay`).
        // Replay tail 0 = exact only: never send fast-seek (issue #22).
        fastSeek: replayTailFrames() > 0 && editState.fastSeekWanted && !editState.exactPending,
      };
      if (state.tube) {
        req.exposure = numberOrUndefined(state.tube.exposure);
        req.bloom = numberOrUndefined(state.tube.bloom);
        req.halo = numberOrUndefined(state.tube.halo);
        req.persistence = numberOrUndefined(state.tube.persistence);
      }
      if (!custom) {
        req.motionPreset = numberOrUndefined(state.paramValues['motion.preset']);
        req.motionAmp = numberOrUndefined(state.paramValues['motion.amp']);
        req.motionPeriodBeats = numberOrUndefined(state.paramValues['motion.period_beats']);
        req.motionPhase = numberOrUndefined(state.paramValues['motion.phase']);
        // `custom` evaluates the oscillation's own tracks per frame (issue #26).
        if (oscPresetName() === 'custom') req.motionTracks = state.motionTracks;
        req.bpm = 120;
      }
      const mixFields = mixPreviewFields();
      if (mixFields) Object.assign(req, mixFields);
      // Live MIDI CC: the engine applies the document's CC bindings to these registry
      // values at the top of every preview tick and rebuilds the Rack graph from them
      // (no invoke per CC message). A custom graph is not derived from the values, so
      // it opts out.
      if (!custom) {
        const base = rackGraphRequest();
        req.ccApply = true;
        req.ccValues = { ...state.paramValues };
        req.ccSource = base.source;
        req.ccMix = base.mix;
      }
      snap.rack = req;
    } else {
      snap.path = wbp().doc ? wbp().doc.path : '';
      snap.project = projectRequest(reset);
    }
    return snap;
  }

  async function renderNow() {
    if (!state.booted) return;
    if (activeSurface() !== 'rack') return;
    if (!sourceChosen()) {
      // Text empty / File tab with no file picked: keep the tube dark, no render, no error.
      if (state.playing) stopPlay(false);
      stopPreview();
      setRunState('ready', 'READY');
      updateRackEmptyState();
      updateRackFacts();
      return;
    }
    if (state.busy) {
      state.queued = true;
      return;
    }
    state.busy = true;
    updateRackResetButton();
    lastRenderAt = performance.now();
    if (!state.playing) setRunState('busy', 'RENDERING…');
    try {
      // The Rack graph is rebuilt from the registry store before every request (a
      // no-op when the key is unchanged or a custom graph owns the graph).
      await refreshRackGraph();
      await refreshRackPreviewGraph();
      if (state.rackError || state.previewGraphError) {
        // Keep the previous preview and the error banner: do not render the stale graph
        // as if the failed edit had succeeded (J3/C8).
        if (state.playing) stopPlay(false);
        setRunState('error', 'ERROR');
        return;
      }
      const snap = buildPreviewSnapshot('rack');
      // The audible play thread gets the same edit: its snapshot swaps at the next
      // frame boundary (a gain/law change retargets the 5 ms ramp; a source/values
      // change recompiles the graph there).
      syncRackPlayRequest();
      if (pv.active && pv.surface === 'rack' && pv.channel) {
        queuePreviewUpdate(snap);
      } else {
        await startPreview('rack', snap);
      }
    } catch (err) {
      const msg = (err && err.message) || String(err);
      state.lastError = msg;
      showError(msg);
      pushLogError(msg);
      if (state.playing) stopPlay(false);
    } finally {
      state.busy = false;
      updateRackResetButton();
      if (state.queued) {
        state.queued = false;
        renderNow();
      }
    }
  }

  function scheduleRender(delay = 45) {
    if (!state.booted) return;
    if (delay > 0) {
      if (renderTimer) clearTimeout(renderTimer);
      renderTimer = setTimeout(() => {
        renderTimer = null;
        renderNow();
      }, delay);
      return;
    }
    // Zero delay: coalesce into a microtask so an edit is not pushed onto the next
    // timer tick (drag latency); multiple edits in the same task share one render.
    if (renderTimer) {
      clearTimeout(renderTimer);
      renderTimer = null;
    }
    if (renderMicrotask) return;
    renderMicrotask = true;
    queueMicrotask(() => {
      renderMicrotask = false;
      renderNow();
    });
  }

  function startPlay() {
    if (state.playing) return;
    if (!sourceChosen()) return;
    clearExactTimer();
    editState.fastSeekWanted = false;
    editState.exactPending = false;
    editState.exactSentAt = 0;
    editState.fastSeekShown = false;
    updateRackSeekTag();
    state.playing = true;
    state.perf.liveFps = 0;
    setRunState('busy', 'RENDERING');
    updateTransport();
    renderNow();
    // Audible Play: the same Space starts the Rack play thread (`rack_play_start`).
    startRackPlayAudio();
  }

  function stopPlay(rerender = true) {
    if (!state.playing) return;
    state.playing = false;
    stopRackPlayAudio();
    state.perf.liveFps = 0;
    flushPerfNotes();
    // Space-stop always sends one exact replay (fastSeek = false): cancel a pending
    // fast-seek edit and let this snapshot be the exact one.
    clearExactTimer();
    editState.fastSeekWanted = false;
    editState.exactPending = true;
    editState.exactSentAt = 0;
    updateTransport();
    // Running → paused: the pill says Rendering while playing, Ready once stopped. An
    // error banner owns the state instead when one is up (showError set it).
    if ($('#errorBanner').hidden && !state.rackUiError) setRunState('ready', 'READY');
    if (rerender) renderNow();
    else {
      // Tell the preview thread to stop ticking; the frame stays on screen.
      pushPlayingState('rack');
      // The debug canvas is paused-only now, so a stop that skips the re-render
      // (reset / Home / error path) still needs its one paused draw.
      requestAnimationFrame(drawDebug);
    }
  }

  function togglePlay() {
    if (state.playing) stopPlay();
    else startPlay();
  }

  // ───────────────────────── Rack audio transport ─────────────────────────
  // Space/Play starts the audible play thread (`rack_play_start`) beside the preview;
  // the transport frame counter and the playing preview follow the thread's
  // `rack_play_status` poll (~15 Hz). A refused start never blocks the transport: the
  // preview keeps its own timer and the audio line carries the error
  // (`preview only — <error>`). `M` / `MUTE` toggles `rack_play_mute`; the document's
  // `mix.mute` seeds the thread at start (a saved muted oscillation starts muted).

  function rackPlayDeviceLabel() {
    const id = appSettings.audioOutputDevice;
    if (!id) return 'default output';
    const devices = wbp().liveDevices || [];
    const dev = devices.find((d) => d && d.id === id);
    return (dev && dev.name) || String(id);
  }

  function updateRackAudioLine() {
    const el = $('#rackAudioLine');
    if (!el) return;
    const rp = state.rackPlay;
    let text;
    if (state.playing) {
      if (rp.running) {
        if (rp.muted) text = 'muted';
        else {
          const fps = Math.round(Number(rp.status && rp.status.fps)
            || (96000 / Math.max(1, sampleBudget())) || 60);
          // Estimated output latency (ring fill + the device's own lead, issue #35):
          // shown once the thread reports one; `bufferedMs` alone is the ring fill.
          const lat = Math.round(Number(rp.status && rp.status.latencyMs) || 0);
          const latText = lat > 0 ? ` \u00b7 ${lat} ms` : '';
          // A device that runs a fallback rate is said out loud (issue #39): the
          // stream is built at the device's rate, not the 96 kHz the app requested.
          const s = rp.status || {};
          const khz = (hz) => {
            const v = Number(hz) / 1000;
            return Number.isFinite(v) && v > 0 ? `${Math.round(v * 10) / 10} kHz` : '';
          };
          const fallback = s.rateFallback
            ? ` \u00b7 ${khz(s.fs)} device (${khz(s.requestedFs)} requested)`
            : '';
          text = `audio: ${rp.deviceLabel || 'default output'} \u00b7 ${fps} fps${latText}${fallback}`;
        }
      } else if (rp.error) {
        text = `preview only \u2014 ${truncateText(rp.error, 44)}`;
      } else {
        text = 'audio: starting\u2026';
      }
    } else {
      text = `audio: preview only \u00b7 ${Math.round(Number(state.preview.playFps) || 10)} fps`;
    }
    if (el.textContent !== text) el.textContent = text;
    // A rejected `rack_play_update` (a bad bed path typed mid-run) rides in the status
    // error while the run keeps playing; show it in the line's title as the tooltip.
    const statusErr = rp.error || (rp.status && rp.status.error) || '';
    const title = statusErr || (rp.status && rp.status.device ? String(rp.status.device) : '');
    if (el.title !== title) el.title = title;
    el.classList.toggle('is-muted', text === 'muted');
    updateMixStreamStat();
  }

  function stopRackPlayAudio() {
    const rp = state.rackPlay;
    rp.gen++;
    if (rp.timer) {
      clearTimeout(rp.timer);
      rp.timer = 0;
    }
    const wasRunning = rp.running;
    rp.running = false;
    rp.status = null;
    rp.error = null;
    rp.muted = Boolean(state.mix.mute);
    if (wasRunning) invoke('rack_play_stop').catch(() => {});
    updateRackAudioLine();
  }

  // A device change while playing: stop the old thread through the next
  // `rack_play_start` (which joins the previous run) and start on the new device.
  function restartRackPlayAudio() {
    if (!state.playing) return;
    const rp = state.rackPlay;
    rp.gen++;
    if (rp.timer) {
      clearTimeout(rp.timer);
      rp.timer = 0;
    }
    rp.running = false;
    rp.status = null;
    rp.error = null;
    startRackPlayAudio();
  }

  async function startRackPlayAudio() {
    const rp = state.rackPlay;
    const gen = ++rp.gen;
    rp.error = null;
    rp.running = false;
    rp.status = null;
    if (state.customGraph) {
      // The play thread compiles its graph from source + values: a custom graph is
      // preview-only until the play request carries one (B30).
      rp.error = 'custom graph \u2014 preview only';
      updateRackAudioLine();
      logUi('custom graph: preview only (the plate graph is what plays)');
      return;
    }
    rp.muted = Boolean(state.mix.mute);
    rp.deviceLabel = rackPlayDeviceLabel();
    updateRackAudioLine();
    const request = rackGraphRequest();
    const options = {
      device: appSettings.audioOutputDevice || null,
      dry: false,
      fromFrame: Math.max(0, Math.round(Number(state.frame) || 0)),
    };
    try {
      const status = await invoke('rack_play_start', { request, options });
      if (gen !== rp.gen || !state.playing) {
        // Stopped or restarted while the thread was opening: do not leave it playing.
        invoke('rack_play_stop').catch(() => {});
        return;
      }
      rp.running = true;
      rp.status = status || null;
      if (status && typeof status.muted === 'boolean') rp.muted = status.muted;
      updateRackAudioLine();
      // The thread is now the picture's producer: hand the preview a live-frames
      // snapshot so it draws the published block instead of the graph (issue #36).
      pushPlayingState('rack');
      scheduleRackPlayPoll(gen);
    } catch (err) {
      if (gen !== rp.gen) return;
      rp.running = false;
      rp.error = errText(err);
      updateRackAudioLine();
      logUi(`rack audio unavailable \u2014 ${rp.error}`);
    }
  }

  function scheduleRackPlayPoll(gen) {
    const rp = state.rackPlay;
    if (rp.timer) clearTimeout(rp.timer);
    const tick = async () => {
      rp.timer = 0;
      if (gen !== rp.gen || !rp.running) return;
      try {
        const status = await invoke('rack_play_status');
        if (gen !== rp.gen) return;
        applyRackPlayStatus(status);
      } catch (err) {
        if (gen !== rp.gen) return;
        rp.running = false;
        rp.error = errText(err);
        updateRackAudioLine();
        return;
      }
      if (gen === rp.gen && rp.running) rp.timer = setTimeout(tick, 66);
    };
    rp.timer = setTimeout(tick, 66);
  }

  // The frame readout + scrub follow the play thread without a full transport redraw
  // (text is written only when it changed).
  function syncRackPlayFrame(frame) {
    const loop = Math.max(1, Math.round(Number(state.motion.loop) || 1));
    const f = ((Math.round(Number(frame) || 0) % loop) + loop) % loop;
    if (f === state.frame) return;
    state.frame = f;
    const tl = $('#timeline');
    if (tl && Number(tl.value) !== f) tl.value = String(f);
    const ratio = loop > 1 ? Math.min(1, Math.max(0, f / (loop - 1))) : 0;
    const pct = `${(ratio * 100).toFixed(2)}%`;
    const fill = $('#rkScrubFill');
    if (fill && fill.style.width !== pct) fill.style.width = pct;
    const thumb = $('#rkScrubThumb');
    if (thumb && thumb.style.left !== pct) thumb.style.left = pct;
    setText('#frameReadout', `FRAME ${String(f).padStart(3, '0')} / ${loop - 1}`);
  }

  function applyRackPlayStatus(status) {
    const rp = state.rackPlay;
    if (!status || typeof status !== 'object') return;
    if (status.running === false) {
      // The thread ended by itself (an error or a device that went away): the preview
      // keeps its own timer and the line carries the reason. With the bus gone the
      // preview goes back to the graph render (issue #36).
      const wasLive = rackLiveFrames();
      rp.running = false;
      rp.status = status;
      rp.error = status.error || 'audio stopped';
      updateRackAudioLine();
      if (wasLive) pushPlayingState('rack');
      return;
    }
    rp.status = status;
    // The frame counter and the preview follow the thread's frame.
    const loop = Math.max(1, Math.round(Number(state.motion.loop) || 1));
    const frame = Math.abs(Math.round(Number(status.frame) || 0)) % loop;
    syncRackPlayFrame(frame);
    updateRackAudioLine();
    // The playing preview follows the thread's frame: keep it on the frame the play
    // thread last rendered (a drift of a frame or two from the preview's own grid is
    // corrected here). While the bus feeds the preview its frames are the thread's own,
    // so there is nothing to correct (issue #36).
    if (state.playing && pv.active && pv.surface === 'rack' && !rackLiveFrames()) {
      const shown = pv.lastHeader && pv.lastHeader.surface === 'rack'
        ? Number(pv.lastHeader.frame) : -1;
      if (shown !== frame) queuePreviewUpdate(buildPreviewSnapshot('rack'));
    }
  }

  // Coalesce the play thread's snapshot updates to one `rack_play_update` per task.
  let rackPlayUpdatePending = false;

  function syncRackPlayRequest() {
    if (!state.rackPlay.running) return;
    if (rackPlayUpdatePending) return;
    rackPlayUpdatePending = true;
    queueMicrotask(() => {
      rackPlayUpdatePending = false;
      if (!state.rackPlay.running) return;
      const request = rackGraphRequest();
      invoke('rack_play_update', { request }).catch(() => {});
    });
  }

  function setMixMute(muted) {
    const next = Boolean(muted);
    if (next === Boolean(state.mix.mute)) {
      syncMixUi();
      return;
    }
    state.mix.mute = next;
    state.rackPlay.muted = next;
    syncMixUi();
    syncRackPreviewMute();
    updateRackAudioLine();
    if (state.playing && state.rackPlay.running) {
      invoke('rack_play_mute', { muted: next })
        .then((status) => {
          if (status && state.rackPlay.running && status.running !== false) {
            state.rackPlay.status = status;
            updateRackAudioLine();
          }
        })
        .catch((err) => logUi(`rack mute failed \u2014 ${errText(err)}`));
    }
    logUi(next ? 'mute on' : 'mute off');
  }

  function toggleMute() {
    setMixMute(!state.mix.mute);
  }

  // The preview draws the muted output as the flat centre trace (`[0, 0]` mix gains):
  // re-send the snapshot while playing, or re-render the paused frame.
  function syncRackPreviewMute() {
    if (!state.booted) return;
    if (state.playing) {
      if (pv.active && pv.surface === 'rack') queuePreviewUpdate(buildPreviewSnapshot('rack'));
    } else if (!state.workbench) {
      scheduleRender(0);
    }
  }

  function toggleLoop() {
    state.loop = !state.loop;
    if (rackUi.loopKey) rackUi.loopKey.setOn(state.loop);
    refreshRackStatus();
    logUi(`loop ${state.loop ? 'on' : 'off'}`);
  }

  function resetFrame() {
    noteTransportMove();
    state.frame = 0;
    updateTransport();
    renderNow();
  }

  function stepFrame(delta) {
    if (state.playing) stopPlay(false);
    noteTransportMove();
    state.frame = (state.frame + delta + state.motion.loop) % state.motion.loop;
    updateTransport();
    scheduleRender(15);
  }

  // ───────────────────────────── boot ─────────────────────────────
  async function boot() {
    if (bootPromise) return bootPromise;
    bootPromise = (async () => {
      try {
        const info = await invoke('boot');
        state.bootInfo = info;
        state.profileLog = Boolean(info.profileLog);
        fillProfiles(info.profiles || []);
        setText('#settingsVersion', `OWB GUI v${info.version || '0'}`);
        setText('#devVersion', `OWB GUI v${info.version || '0'}`);
        // The mixer's input picker before the Rack rocker is built: STREAM is offered
        // only when the host reports a capture device.
        await loadMixInputs();
        // Build the registry-driven Rack and seed the render state before the first
        // graph is built, so every row and every rendered frame reads the same store.
        // `booted` stays false until both finish: an early edit can never hit a null
        // `state.tube` (J17).
        await initParamRack();
        await loadSettings();
        state.booted = true;
        updateRackResetButton();
        setProjectMode();
        updateProfileCard();
        updateJsonPreview(true);
        updateTransport();
        updateRackEmptyState();
        updateRackFacts();
        setRunState('ready', 'READY');
        await renderNow();
        await waitForRackIdle();
      } catch (err) {
        const msg = (err && err.message) || String(err);
        setRunState('error', 'OFFLINE');
        showError(msg);
      }
    })();
    return bootPromise;
  }

  function fillProfiles(profiles) {
    const sel = $('#selProfile');
    sel.innerHTML = '';
    for (const p of profiles) {
      const opt = document.createElement('option');
      opt.value = p.name;
      opt.textContent = p.name;
      sel.appendChild(opt);
    }
    sel.value = state.preview.profile;
    if (sel.value !== state.preview.profile && profiles.length) {
      state.preview.profile = profiles[0].name;
      sel.value = state.preview.profile;
    }
  }

  function profileInfo() {
    const infos = (state.bootInfo && state.bootInfo.profiles) || [];
    return infos.find((p) => p.name === state.preview.profile) || null;
  }

  function updateProfileCard() {
    const p = profileInfo();
    $('#profileName').textContent = state.preview.profile;
    $('#profileTag').textContent = state.preview.profile.toUpperCase();
    if (!p) return;
    $('#profileDesc').textContent = p.note || '';
    $('#profileFs').textContent = `${Math.round(p.fs / 1000)} kHz`;
    $('#profileCoupling').textContent = p.coupling;
    $('#profileTau').textContent = `${p.phosphorTauMs} ms`;
  }

  // ───────────────────────── preview frames → UI ─────────────────────────
  // Frames arrive on the preview channel (see preview.rs): `[u32 LE header_len]
  // [header JSON][RGBA8 pixels]`. The heavy work — wrapping the pixels in an
  // ImageData view and painting them — happens in `preview-worker.js` on an
  // OffscreenCanvas; this thread only parses the small header, acknowledges the
  // frame and transfers the buffer. Steady-state playback writes no DOM at all.

  const PreviewChannel = TAURI && TAURI.core && TAURI.core.Channel;
  let mockChannelId = 0;

  function makePreviewChannel() {
    if (PreviewChannel) return new PreviewChannel();
    // A bridge without a Channel class (a test mock): the same `__CHANNEL__:<id>`
    // `toJSON` contract Tauri's IPC uses to resolve a channel argument.
    const id = `mock-${++mockChannelId}`;
    const channel = { onmessage: null };
    channel.toJSON = () => `__CHANNEL__:${id}`;
    return channel;
  }

  function previewCanvasEl(key) {
    if (key === 'rack') return $('#scopeCanvas');
    if (key === 'project') return $('#wbCanvas');
    if (key === 'stage') return $('#stageCanvas');
    return null;
  }

  function ensurePreviewWorker() {
    if (pv.worker || pv.noWorker) return pv.worker;
    if (typeof Worker !== 'function' || typeof OffscreenCanvas !== 'function') {
      pv.noWorker = true;
      return null;
    }
    try {
      const worker = new Worker('preview-worker.js');
      worker.onmessage = (event) => {
        const msg = event.data;
        if (msg && msg.type === 'drawn') {
          pv.lastDrawMs = Number(msg.drawMs) || 0;
          pv.framesDrawn++;
          state.perf.drawMs = pv.lastDrawMs;
          noteStageDrawn();
        }
      };
      worker.onerror = () => {
        pv.noWorker = true;
      };
      pv.worker = worker;
      return worker;
    } catch (err) {
      pv.noWorker = true;
      return null;
    }
  }

  // Transfer one canvas to the draw worker (once per canvas). Without a worker
  // the same canvas is painted on the main thread from the ImageData view.
  function ensureCanvasRegistered(key) {
    if (pv.registered.has(key)) return;
    const canvas = previewCanvasEl(key);
    if (!canvas) return;
    const screen = key === 'rack' ? $('#scopeScreen') : (key === 'project' ? $('#wbScreen') : null);
    if (screen) {
      // One-time class flip: the canvas is the visible surface from here on.
      if (!screen.classList.contains('raw-mode')) screen.classList.add('raw-mode');
      if (!screen.classList.contains('has-frame')) screen.classList.add('has-frame');
    }
    const worker = ensurePreviewWorker();
    if (worker && typeof canvas.transferControlToOffscreen === 'function') {
      try {
        const offscreen = canvas.transferControlToOffscreen();
        worker.postMessage({ type: 'register', key, canvas: offscreen }, [offscreen]);
        pv.registered.add(key);
        return;
      } catch (err) {
        pv.noWorker = true;
      }
    }
    pv.registered.add(key);
  }

  function previewTargets(surface) {
    const targets = [surface];
    if (pv.stageActive) targets.push('stage');
    return targets;
  }

  function noteStageDrawn() {
    if (!state.stage.active) return;
    const now = performance.now();
    const times = state.stage.frameTimes;
    times.push(now);
    while (times.length > 2 && now - times[0] > 1000) times.shift();
    if (times.length >= 2) {
      const span = times[times.length - 1] - times[0];
      state.stage.fps = span > 0 ? ((times.length - 1) * 1000) / span : 0;
    }
  }

  function postPreviewFrame(header, buffer, offset, bytes) {
    const targets = previewTargets(pv.surface);
    const w = Number(header.previewRes) || 0;
    const h = w;
    if (pv.worker) {
      // Transfer the received buffer untouched (the JSON header stays at the front;
      // the worker views the pixels at `offset`) so neither side copies the frame.
      pv.worker.postMessage({ type: 'frame', targets, header, buffer, offset, bytes, w, h }, [buffer]);
      return;
    }
    // Fallback (no Worker / OffscreenCanvas): main-thread draw, coalesced to one
    // animation frame; a newer frame replaces the waiting one.
    pv.pending = { targets, header, buffer, offset, bytes, w, h };
    if (!pv.drawRaf) pv.drawRaf = requestAnimationFrame(drawPreviewMain);
  }

  function drawPreviewMain() {
    pv.drawRaf = 0;
    const job = pv.pending;
    pv.pending = null;
    if (!job) return;
    const t0 = performance.now();
    for (const key of job.targets) {
      const canvas = previewCanvasEl(key);
      if (!canvas) continue;
      if (canvas.width !== job.w) canvas.width = job.w;
      if (canvas.height !== job.h) canvas.height = job.h;
      const ctx = canvas.getContext('2d');
      if (!ctx) continue;
      const view = new Uint8ClampedArray(job.buffer, job.offset, job.bytes);
      ctx.putImageData(new ImageData(view, job.w, job.h), 0, 0);
    }
    pv.lastDrawMs = performance.now() - t0;
    pv.framesDrawn++;
    state.perf.drawMs = pv.lastDrawMs;
    noteStageDrawn();
  }

  function sendPreviewAck(frame) {
    invoke('preview_ack', { frame }).catch(() => {});
  }

  function handlePreviewError(gen, msg) {
    if (gen !== pv.gen) return;
    const text = String(msg || 'preview failed');
    state.lastError = text;
    pv.active = false;
    showError(text);
    showStageError(text);
    pushLogError(text);
    if (state.playing) stopPlay(false);
    if (wbp().playing) {
      wbp().playing = false;
      updateWbTransport();
    }
  }

  // Throttle for the playing readout pass (B03): the last time the project readouts ran
  // from a playing header.
  let lastProjectUiAt = 0;

  // One frame arrived on the channel: parse the header, acknowledge the frame, hand
  // the buffer to the worker. No DOM here — live playback must not lay out (the one
  // exception is the ~15 Hz project readout pass at the end, see below).
  function onPreviewMessage(gen, message) {
    if (gen !== pv.gen) return;
    const t0 = performance.now();
    const epochNow = epochNowMs(t0);
    if (!(message instanceof ArrayBuffer)) {
      const text = typeof message === 'string'
        ? message
        : (message && typeof message === 'object' && message.error ? message.error : '');
      if (text) handlePreviewError(gen, text);
      return;
    }
    const view = new Uint8Array(message);
    if (view.byteLength < 4) return;
    const headerLen = new DataView(message, 0, 4).getUint32(0, true);
    const offset = 4 + headerLen;
    if (view.byteLength < offset) return;
    let header;
    try {
      header = JSON.parse(META_DECODER.decode(view.subarray(4, offset)));
    } catch (err) {
      return;
    }
    const imageBytes = Number(header.imageBytes) || (view.byteLength - offset);
    if (view.byteLength - offset < imageBytes) return;

    // The real transport of this frame: the preview thread's header stamp → now.
    const transportMs = headerTransportMs(header, epochNow);
    pv.lastTransportMs = transportMs;

    // Ack the frame: the Rust thread releases it from the in-flight window (up to
    // PLAY_WINDOW frames while playing; a paused exact frame waits for the drain).
    sendPreviewAck(header.frame);

    const now = performance.now();
    if (pv.lastRxAt) {
      pv.periodMs = now - pv.lastRxAt;
      pv.periods.push(pv.periodMs);
      if (pv.periods.length > 240) pv.periods.shift();
    }
    pv.lastRxAt = now;
    pv.framesRx++;
    pv.lastHeader = header;
    // Clearing a previous error is a DOM write: only do it when there is one, so
    // steady-state playback never dirties style (the read is free). A Stage error
    // badge clears on the next frame that lands, so a failed update never sticks.
    if (state.lastError !== null || state.rackUiError || !$('#errorBanner').hidden
        || (state.stage.active && !$('#stageErr').hidden)) {
      state.lastError = null;
      hideError();
      hideStageError();
    }
    syncPreviewState(header);
    if (header.surface !== 'project' && Array.isArray(header.cc) && header.cc.length) {
      applyCcEcho(header.cc);
    }

    postPreviewFrame(header, message, offset, imageBytes);

    // JS work in this callback after the channel entered: header parse, ack send and
    // the buffer hand-off to the draw worker. Not the transport — that is `transportMs`,
    // measured from the header's `sentAtMs` stamp (#50).
    const handleMs = performance.now() - t0;
    pv.lastHandleMs = handleMs;
    if (state.profileLog) streamPerfNote(header, handleMs, transportMs);
    if (!header.playing) {
      applyFrameHeaderToUi(header);
      lastProjectUiAt = 0;
    } else if (header.surface === 'project' && now - lastProjectUiAt >= 66) {
      // While the SEQ preview plays, the readouts (beat, carriage, OSD, cue selection,
      // Stage HUD) follow the pushed header too. The frame path itself stays DOM-free:
      // this pass is throttled to ~15 Hz so steady-state playback keeps its T6 budget.
      lastProjectUiAt = now;
      applyProjectHeaderToUi(header);
    }
  }

  // Keep JS transport state in step with the frames without writing the DOM.
  function headerToMeta(header) {
    const prev = state.lastShown || {};
    return {
      mime: 'image/rgba',
      rgb: true,
      preview: true,
      width: header.previewRes,
      height: header.previewRes,
      resolution: header.previewRes,
      simResolution: header.simRes,
      frameIndex: header.frame,
      frameN: header.frameN,
      scopeFps: header.scopeFps,
      streamFs: 96000,
      totalMs: header.totalMs,
      evalMs: header.evalMs,
      crtMs: header.crtMs,
      advanceMs: header.advanceMs,
      encodeMs: 0,
      nodes: Number(prev.nodes) || 0,
      sink: prev.sink || '',
      order: prev.order || [],
      profile: state.preview.profile,
      look: state.preview.look,
      imageBytes: header.imageBytes,
      xformParams: prev.xformParams || [],
      energyPeak: prev.energyPeak == null ? null : prev.energyPeak,
      litFraction: prev.litFraction == null ? null : prev.litFraction,
      debug: prev.debug || null,
      beat: header.beat,
      playing: Boolean(header.playing),
      gains: header.gains,
      mute: header.mute,
      cc: header.cc || [],
    };
  }

  function syncPreviewState(header) {
    if (header.surface === 'project') {
      wbp().beat = Number(header.beat) || 0;
      // The thread stopped ticking on its own (timeline end without loop): the
      // transport is paused now even though the front end did not ask for it.
      if (!header.playing && wbp().playing) {
        wbp().playing = false;
        updateWbTransport();
      }
      wbp().meta = Object.assign(wbp().meta || {}, {
        width: header.previewRes,
        height: header.previewRes,
        resolution: header.previewRes,
        simResolution: header.simRes,
        frameIndex: header.frame,
        frameN: header.frameN,
        scopeFps: header.scopeFps,
        totalMs: header.totalMs,
        evalMs: header.evalMs,
        crtMs: header.crtMs,
        imageBytes: header.imageBytes,
        beat: wbp().beat,
        totalBeats: Number(header.totalBeats) || 0,
        bpm: Number(header.bpm) || 0,
        looping: Boolean(header.looping),
      });
    } else {
      // While the audible play thread runs it owns the frame counter and the preview
      // follows it (the `rack_play_status` poll); the preview's own frame index is
      // only authoritative for the preview-only transport.
      if (!state.rackPlay.running) state.frame = Math.max(0, Math.round(Number(header.frame) || 0));
      const meta = headerToMeta(header);
      state.lastShown = meta;
      state.lastResp = meta;
      // LOOP off: stop on the last frame (the thread wraps only while looping).
      if (state.playing && !state.loop && state.frame >= Math.max(0, state.motion.loop - 1)) {
        setTimeout(() => { if (state.playing) stopPlay(false); }, 0);
      }
    }
  }

  // Paused / on-demand frame: refresh the readouts once. Live playback frames skip
  // this entirely — no DOM writes during playback (T6).
  function applyFrameHeaderToUi(header) {
    const r = (v, d = 1) => (Number.isFinite(Number(v)) ? Number(v).toFixed(d) : '—');
    state.perf.handleMs = pv.lastHandleMs;
    state.perf.transportMs = pv.lastTransportMs;
    state.perf.applyMs = 0;
    state.perf.decodeMs = 0;
    state.perf.drawMs = pv.lastDrawMs;
    if (Number(header.fps) > 0) state.perf.liveFps = Number(header.fps);
    if (header.surface === 'project') {
      applyProjectHeaderToUi(header);
      return;
    }
    // Fast-seek status: MOD · SEEK is shown while a fast-seek frame is on
    // screen and the exact replay has not run yet.
    if (header.playing === false) {
      const now = performance.now();
      if (editState.exactPending && editState.exactSentAt && now >= editState.exactSentAt) {
        editState.exactPending = false;
        editState.fastSeekShown = false;
        updateRackSeekTag();
      } else if (editState.fastSeekWanted && !editState.exactPending && pv.sentFastSeek) {
        editState.fastSeekShown = true;
        updateRackSeekTag();
      }
    }
    updatePerfUi();
    const meta = state.lastShown || headerToMeta(header);
    setText('#mTotalMs', r(header.totalMs, 1));
    setText('#mEvalMs', `${r(header.evalMs, 2)} ms`);
    setText('#mCrtMs', `${r(header.crtMs, 1)} ms`);
    setText('#mAdvanceMs', `${r(header.advanceMs, 1)} ms`);
    setText('#mSamples', String(header.frameN));
    setText('#mScopeFps', `${r(header.scopeFps, 2)} Hz`);
    const budgetPct = Number(header.evalMs) / 16.6667 * 100;
    const pct = Math.round(Number.isFinite(budgetPct) ? budgetPct : 0);
    setText('#mBudgetPct', `${pct} %`);
    const fill = $('#budgetFill');
    if (fill) {
      const fillW = `${Math.min(100, pct)}%`;
      if (fill.style.width !== fillW) fill.style.width = fillW;
      fill.classList.toggle('warn', pct > 100 && pct <= 200);
      fill.classList.toggle('over', pct >200);
    }
    updateTransport(meta);
    if ($('#errorBanner').hidden && !state.rackUiError) setRunState('ready', 'READY');
    if (debugTraceWanted()) refreshDebugTrace();
    else drawDebug();
  }

  function applyProjectHeaderToUi(header) {
    const r = (v, d = 1) => (Number.isFinite(Number(v)) ? Number(v).toFixed(d) : '—');
    const screen = $('#wbScreen');
    if (screen && !screen.classList.contains('has-frame')) screen.classList.add('has-frame');
    const p = wbp();
    const doc = p.doc;
    const meta = p.meta || {};
    const beat = Number(p.beat) || 0;
    const total = Number(meta.totalBeats || (doc ? doc.totalBeats : 0)) || 0;
    const cue = wbCueFor(beat);
    const previewRes = Number(header.previewRes) || Number(meta.width) || 512;
    const scopeFps = Number(header.scopeFps) || 60;
    const frameN = Number(header.frameN) || (doc ? Number(doc.samplesPerFrame) : 1600) || 1600;
    const frameIdx = Number(header.frame) || 0;
    const bpm = Number(header.bpm) || (doc ? Number(doc.bpm) : 120) || 120;
    const seconds = bpm > 0 ? (beat * 60) / bpm : 0;
    setText('#wbOsdRes', `${previewRes}²`);
    setText('#wbOsdBeat', `BEAT ${beat.toFixed(2)}`);
    setText('#wbOsdProfile', String((cue && cue.profile) || state.preview.profile || '').toUpperCase());
    setText('#seqScopeHz', scopeFps.toFixed(2));
    if (cue) setText('#wbOsdCue', `SCENE ${seqPad2(cue.index + 1)} · ${cueLabel(cue).toUpperCase()}`);
    setText(
      '#wbBeatLine',
      `FRAME ${String(frameIdx).padStart(3, '0')} · ${seconds.toFixed(3)} S · ${frameN} SMP @ 96 KHZ`
    );
    setText('#wbOsdMs', `${r(header.totalMs, 1)} ms`);
    if (doc) {
      updateSeqBeatUi(doc, beat, total, cue);
      if (cue && p.metaCue !== cue.index) {
        p.metaCue = cue.index;
        if (p.selCue !== cue.index) updateSeqSelection(cue.index);
      }
    }
    if (state.stage.active) hideStageError();
    const slider = $('#wbBeat');
    if (slider && document.activeElement !== slider && doc) slider.value = String(beat);
    updateStageHud();
  }

  // The developer drawer's debug trace / energy stats are reads the binary preview
  // does not carry (they are computed only on a full `render`): when the trace pane
  // is open, fetch one paused JSON render for the current frame and draw from it.
  let debugTraceBusy = false;

  async function refreshDebugTrace() {
    if (!state.booted || state.playing || debugTraceBusy || !debugTraceWanted()) return;
    let graph;
    if (state.customGraph) graph = JSON.stringify(state.customGraph);
    else if (state.previewGraph) graph = state.previewGraph;
    else if (state.rackGraph) graph = state.rackGraph;
    else return;
    debugTraceBusy = true;
    try {
      const req = {
        graph,
        frame: state.frame,
        profile: state.preview.profile,
        resolution: state.preview.res,
        look: state.preview.look,
        streamFs: 96000,
        samples: sampleBudget(),
        exposure: state.tube.exposure,
        bloom: state.tube.bloom,
        halo: state.tube.halo,
        persistence: state.tube.persistence,
        animate: 'off',
        loopFrames: state.motion.loop,
        seedParams: Boolean(state.customGraph),
        reset: false,
        debug: true,
        preview: false,
        previewResolution: null,
        fastSeek: false,
      };
      if (!state.customGraph) {
        req.motionPreset = numberOrUndefined(state.paramValues['motion.preset']);
        req.motionAmp = numberOrUndefined(state.paramValues['motion.amp']);
        req.motionPeriodBeats = numberOrUndefined(state.paramValues['motion.period_beats']);
        req.motionPhase = numberOrUndefined(state.paramValues['motion.phase']);
        if (oscPresetName() === 'custom') req.motionTracks = state.motionTracks;
        req.bpm = 120;
      }
      const resp = await invoke('render', { req });
      if (!resp || !resp.debug || state.playing) return;
      state.lastResp = resp;
      const r = (v, d = 1) => (Number.isFinite(v) ? v.toFixed(d) : '—');
      setText('#mSeam', r(resp.debug.seamJump, 5));
      setText('#mPeak', Number.isFinite(resp.energyPeak)
        ? (resp.energyPeak >= 100 || (resp.energyPeak > 0 && resp.energyPeak < 0.01)
            ? resp.energyPeak.toExponential(2)
            : resp.energyPeak.toFixed(2))
        : '—');
      setText('#mLit', `${r(Number(resp.litFraction) * 100, 2)} %`);
      setText('#mNodes', String(resp.nodes));
      setText('#debugSamples', resp.debug ? `${resp.debug.n} samples` : 'no samples');
      setText('#legendSeam', resp.debug ? r(resp.debug.seamJump, 4) : '—');
      setText('#factNodes', String(resp.nodes));
      setText('#factSink', resp.sink || '');
      updatePipelineUi(resp);
      drawDebug();
    } catch (err) {
      // The trace is a developer read; preview errors have their own banner path.
    } finally {
      debugTraceBusy = false;
    }
  }

  function updatePipelineUi(resp) {
    const g = state.rackGraphObj || state.customGraph;
    const kindById = new Map(((g && g.nodes) || []).map((n) => [n.id, n.kind]));
    const pipeKey = (resp.order || []).map((id) => `${id}:${kindById.get(id) || ''}`).join('|');
    if (state.perf.pipelineKey === pipeKey) return;
    state.perf.pipelineKey = pipeKey;
    const pipe = $('#pipeline');
    if (!pipe) return;
    pipe.innerHTML = '';
    (resp.order || []).forEach((id, i) => {
      const div = document.createElement('div');
      div.className = 'pipe-node';
      const idx = document.createElement('span');
      idx.className = 'idx';
      idx.textContent = String(i + 1).padStart(2, '0');
      const kind = document.createElement('span');
      kind.className = 'kind';
      kind.textContent = id;
      const pill = document.createElement('span');
      pill.className = 'kind-pill';
      pill.textContent = kindById.get(id) || 'node';
      div.append(idx, kind, pill);
      pipe.appendChild(div);
    });
    setText('#pipelineCount', `${resp.nodes} nodes`);
  }

  // ───────────────────────── preview control ─────────────────────────
  // One preview thread at a time: `preview_start` replaces whatever was running.
  function stopPreview() {
    const wasActive = pv.active;
    pv.gen++;
    pv.active = false;
    pv.surface = null;
    pv.channel = null;
    pv.snapshot = null;
    pv.sentFastSeek = false;
    resetPreviewFlush();
    if (wasActive) invoke('preview_stop').catch(() => {});
  }

  // Drop a queued snapshot flush (a surface switch or stop makes it stale).
  function resetPreviewFlush() {
    if (pv.flushRaf) pv.flushRaf = 0;
    pv.pendingSnapshot = null;
  }

  async function startPreview(surface, snap) {
    const gen = ++pv.gen;
    pv.active = false;
    pv.surface = surface;
    pv.snapshot = snap;
    pv.channel = null;
    pv.sentFastSeek = Boolean(surface === 'rack' && snap && snap.rack && snap.rack.fastSeek);
    if (surface === 'rack' && snap && snap.rack && !snap.rack.fastSeek && editState.exactPending) {
      editState.exactSentAt = performance.now();
    }
    resetPreviewFlush();
    pv.lastRxAt = 0;
    pv.periods = [];
    pv.periodMs = 0;
    pv.framesRx = 0;
    ensureCanvasRegistered(surface);
    if (pv.stageActive) ensureCanvasRegistered('stage');
    const channel = makePreviewChannel();
    channel.onmessage = (message) => onPreviewMessage(gen, message);
    pv.channel = channel;
    try {
      await invoke('preview_start', { channel, req: snap });
      if (gen === pv.gen) pv.active = true;
    } catch (err) {
      handlePreviewError(gen, (err && err.message) || String(err));
    }
  }

  // Coalesce snapshot updates to one `preview_update` per task/microtask; the thread
  // samples the newest snapshot, so only the last one matters. `set_param` writes are
  // already coalesced to one rAF flush, so this is at most one update per edited frame;
  // flushing in a microtask (instead of waiting for another vsync) keeps the drag
  // budget under 40 ms.
  function queuePreviewUpdate(snap) {
    if (pv.snapshot && pv.snapshot.surface !== snap.surface) return;
    pv.pendingSnapshot = snap;
    if (pv.flushRaf) return;
    pv.flushRaf = 1;
    queueMicrotask(() => {
      pv.flushRaf = 0;
      const next = pv.pendingSnapshot;
      pv.pendingSnapshot = null;
      if (!next || !pv.active || !pv.channel || next.surface !== pv.surface) return;
      pv.snapshot = next;
      pv.sentFastSeek = Boolean(next.surface === 'rack' && next.rack && next.rack.fastSeek);
      if (next.surface === 'rack' && next.rack && !next.rack.fastSeek && editState.exactPending) {
        editState.exactSentAt = performance.now();
      }
      invoke('preview_update', { req: next }).catch((err) => {
        handlePreviewError(pv.gen, (err && err.message) || String(err));
      });
    });
  }

  // Flip the snapshot's `playing` flag without rebuilding the graph (used when the
  // transport stops without a re-render, so the thread stops ticking).
  function pushPlayingState(surface) {
    if (!pv.active || pv.surface !== surface) return;
    try {
      const snap = buildPreviewSnapshot(surface, false);
      if (snap) queuePreviewUpdate(snap);
    } catch (err) {
      // Best effort: the next full render replaces the snapshot anyway.
    }
  }

  function updatePerfUi() {
    const p = state.perf;
    setText('#mTransportMs', Number.isFinite(p.transportMs) ? `${p.transportMs.toFixed(2)} ms` : '—');
    setText('#mHandleMs', p.handleMs ? `${p.handleMs.toFixed(1)} ms` : '—');
    setText('#mApplyMs', p.applyMs ? `${p.applyMs.toFixed(1)} ms` : '—');
    setText('#mDecodeMs', p.decodeMs ? `${p.decodeMs.toFixed(1)} ms` : '—');
    setText('#mLiveFps', p.liveFps > 0 ? `${p.liveFps.toFixed(1)}` : '—');
  }

  function flushPerfNotes() {
    const p = state.perf;
    if (p.flushTimer) { clearTimeout(p.flushTimer); p.flushTimer = null; }
    if (!p.pending.length) return;
    const payload = p.pending.join('\n');
    p.pending = [];
    invoke('profile_note', { line: payload }).catch(() => {});
  }

  function streamPerfNote(header, handleMs, transportMs) {
    if (!state.profileLog) return;
    const p = state.perf;
    const drawMs = +Number(p.drawMs || 0).toFixed(2);
    const backendMs = +Number(header.totalMs || 0).toFixed(3);
    const entry = {
      ts: Date.now(),
      frame: header.frame,
      surface: header.surface,
      playing: Boolean(header.playing),
      res: header.previewRes,
      simRes: header.simRes,
      look: state.preview.look,
      profile: state.preview.profile,
      mime: 'image/rgba',
      backendMs,
      evalMs: +Number(header.evalMs || 0).toFixed(3),
      crtMs: +Number(header.crtMs || 0).toFixed(3),
      encodeMs: 0,
      advanceMs: +Number(header.advanceMs || 0).toFixed(3),
      imageBytes: header.imageBytes,
      // Transport: the preview thread's header stamp → this channel callback entering
      // (the real send→receive path, #50). handleMs is the JS work after the callback
      // entered (header parse, ack, buffer hand-off); the worker's draw time is `drawMs`.
      transportMs: Number.isFinite(transportMs) ? +transportMs.toFixed(2) : null,
      handleMs: +Number(handleMs || 0).toFixed(2),
      applyMs: 0,
      decodeMs: 0,
      drawMs,
      liveFps: +Number(p.liveFps || 0).toFixed(2),
      debugBytes: 0,
      beat: +Number(header.beat || 0).toFixed(4),
      gains: header.gains,
      mute: Boolean(header.mute),
      cc: 0,
      header: {
        fps: +Number(header.fps || 0).toFixed(2),
        frame: header.frame,
        imageBytes: header.imageBytes,
        previewRes: header.previewRes,
        simRes: header.simRes,
        backendMs,
        drawMs,
      },
    };
    p.pending.push(JSON.stringify(entry));
    if (p.pending.length >= 20) flushPerfNotes();
    else if (!p.flushTimer) p.flushTimer = setTimeout(flushPerfNotes, 1000);
  }

  function pushLogError(msg) {
    const t = new Date().toLocaleTimeString([], { hour12: false, hour: '2-digit', minute: '2-digit', second: '2-digit' });
    state.logs.unshift({ t, line: msg.slice(0, 90), err: true });
    state.logs = state.logs.slice(0, 8);
    renderLogs();
  }

  function renderLogs() {
    const box = $('#sessionLog');
    if (!box) return;
    // The log lives in a closed section of the hidden developer drawer: rebuilding its
    // rows on every 4th playback frame was pure DOM churn. The section's toggle redraws
    // it when it opens.
    const sec = $('#devSecSession');
    if (!drawerOpen || !sec || !sec.open) return;
    box.innerHTML = '';
    if (!state.logs.length) {
      const d = document.createElement('div');
      d.className = 'log-line';
      d.innerHTML = '<span class="log-time">—</span><span>No renders yet</span>';
      box.appendChild(d);
      return;
    }
    for (const l of state.logs) {
      const d = document.createElement('div');
      d.className = 'log-line' + (l.err ? ' err' : '');
      const t = document.createElement('span');
      t.className = 'log-time';
      t.textContent = l.t;
      const s = document.createElement('span');
      s.textContent = l.line;
      d.append(t, s);
      box.appendChild(d);
    }
  }

  // ───────────────────────────── debug canvas ─────────────────────────────
  // `rectCssW/rectCssH` cache the `.debug-wrap` border-box size so drawDebug()
  // never reads layout in its hot path (issue #47: getBoundingClientRect was
  // 38.8 ms self, top JS entry, and forced one layout per frame). The
  // ResizeObserver fills it; 0 means "unknown" and drawDebug() measures once.
  const debugVis = {
    pts: null, n: 0, z: null, cssW: 0, cssH: 0, pad: 18, hover: -1, mouse: null,
    grid: null, gridKey: '', rectCssW: 0, rectCssH: 0,
  };

  function hexToRgb(hex) {
    const v = parseInt(hex.slice(1), 16);
    return [(v >> 16) & 255, (v >> 8) & 255, v & 255];
  }
  const SPEED_STOPS = [
    [0.0, hexToRgb('#58ffa8')],
    [0.45, hexToRgb('#ffd166')],
    [1.0, hexToRgb('#ff7b6b')],
  ];
  function speedColor(speed) {
    const t = Math.min(1, Math.max(0, Math.log1p(speed * 90) / Math.log1p(10)));
    let a = SPEED_STOPS[0];
    let b = SPEED_STOPS[SPEED_STOPS.length - 1];
    for (let i = 0; i < SPEED_STOPS.length - 1; i++) {
      if (t >= SPEED_STOPS[i][0] && t <= SPEED_STOPS[i + 1][0]) {
        a = SPEED_STOPS[i];
        b = SPEED_STOPS[i + 1];
        break;
      }
    }
    const k = b[0] === a[0] ? 0 : (t - a[0]) / (b[0] - a[0]);
    const c = a[1].map((v, i) => Math.round(v + (b[1][i] - v) * k));
    return `rgb(${c[0]}, ${c[1]}, ${c[2]})`;
  }

  // Populate the cached `.debug-wrap` size if it is unknown. Measuring is the
  // only thing on the draw path that can force a layout, so it happens once:
  // on the first draw, or whenever the cache is empty/degenerate (< 4 px = the
  // pane is hidden). Everything else comes from the ResizeObserver.
  function measureDebugPane() {
    if (debugVis.rectCssW >= 4 && debugVis.rectCssH >= 4) return;
    const wrap = $('#debugCanvas').parentElement;
    const rect = wrap.getBoundingClientRect(); // border box, same as before
    debugVis.rectCssW = rect.width;
    debugVis.rectCssH = rect.height;
  }

  function drawDebug() {
    const canvas = $('#debugCanvas');
    measureDebugPane();
    const rectW = debugVis.rectCssW;
    const rectH = debugVis.rectCssH;
    if (rectW < 4 || rectH < 4) return;
    const dpr = Math.min(2, window.devicePixelRatio || 1);
    const W = Math.max(64, Math.floor(rectW));
    const H = Math.max(64, Math.floor(rectH));
    if (canvas.width !== Math.floor(W * dpr) || canvas.height !== Math.floor(H * dpr)) {
      canvas.width = Math.floor(W * dpr);
      canvas.height = Math.floor(H * dpr);
    }
    const ctx = canvas.getContext('2d');
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, W, H);

    // backdrop
    ctx.fillStyle = '#050a0b';
    ctx.fillRect(0, 0, W, H);
    const pad = 18;
    const side = Math.min(W, H) - pad * 2;
    const cx = W / 2;
    const cy = H / 2;
    const scale = side / 2;
    const X = (x) => cx + x * scale;
    const Y = (y) => cy + y * scale;
    debugVis.cssW = W;
    debugVis.cssH = H;
    debugVis.pad = pad;
    debugVis.cx = cx;
    debugVis.cy = cy;
    debugVis.scale = scale;

    // grid is look-constant for a given canvas size + dpr: cache it once
    // in an offscreen canvas instead of re-stroking ~90 lines every frame.
    const gridKey = `${W}x${H}@${dpr}`;
    if (debugVis.gridKey !== gridKey) {
      const gc = document.createElement('canvas');
      gc.width = Math.floor(W * dpr);
      gc.height = Math.floor(H * dpr);
      const g = gc.getContext('2d');
      g.setTransform(dpr, 0, 0, dpr, 0, 0);
      g.lineWidth = 1;
      g.strokeStyle = 'rgba(160, 214, 194, 0.07)';
      for (let i = 0; i <= 8; i++) {
        const t = i / 8;
        const p = pad + t * side;
        g.beginPath(); g.moveTo(p, pad); g.lineTo(p, pad + side); g.stroke();
        g.beginPath(); g.moveTo(pad, p); g.lineTo(pad + side, p); g.stroke();
      }
      g.strokeStyle = 'rgba(160, 214, 194, 0.18)';
      g.beginPath();
      g.moveTo(cx, pad); g.lineTo(cx, pad + side);
      g.moveTo(pad, cy); g.lineTo(pad + side, cy);
      g.stroke();
      g.strokeStyle = 'rgba(160, 214, 194, 0.22)';
      for (let i = 0; i <= 8; i++) {
        const p = pad + (i / 8) * side;
        const len = i === 4 ? 5 : 2.5;
        g.beginPath();
        g.moveTo(p, pad); g.lineTo(p, pad + len);
        g.moveTo(p, pad + side - len); g.lineTo(p, pad + side);
        g.moveTo(pad, p); g.lineTo(pad + len, p);
        g.moveTo(pad + side - len, p); g.lineTo(pad + side, p);
        g.stroke();
      }
      g.fillStyle = 'rgba(160, 214, 194, 0.3)';
      g.font = '8px "JetBrains Mono", ui-monospace, monospace';
      g.fillText('+1', pad + side - 10, pad + side + 11);
      g.fillText('−1', pad - 12, pad - 6);
      debugVis.grid = gc;
      debugVis.gridKey = gridKey;
    }
    ctx.drawImage(debugVis.grid, 0, 0, W, H);

    const dbg = state.lastResp && state.lastResp.debug;
    const empty = $('#debugEmpty');
    if (!dbg || !dbg.xy || dbg.xy.length < 4) {
      debugVis.pts = null;
      if (empty) empty.hidden = false;
      return;
    }
    if (empty) empty.hidden = true;
    const n = dbg.n;
    const xy = dbg.xy;
    const pts = new Float32Array(n * 2);
    for (let i = 0; i < n; i++) {
      pts[i * 2] = xy[i * 2];
      pts[i * 2 + 1] = xy[i * 2 + 1];
    }
    debugVis.pts = pts;
    debugVis.n = n;
    debugVis.z = dbg.z || null;

    // trace segments — batched into speed buckets (one stroke per bucket)
    // so a 1600-sample frame stays interactive; while playing, draw every
    // other sample (800 segments) and skip the dots; paused frames are exact.
    const BUCKETS = 12;
    const paths = Array.from({ length: BUCKETS }, () => new Path2D());
    const allPath = new Path2D();
    const dotPaths = Array.from({ length: BUCKETS }, () => new Path2D());
    const blankPath = new Path2D();
    const speeds = new Float32Array(n);
    const bucketOf = (sp) => Math.min(BUCKETS - 1, Math.max(0, Math.floor((Math.log1p(sp * 90) / Math.log1p(10)) * BUCKETS)));
    let hasBlank = false;
    const decim = state.playing && n > 400 ? 2 : 1;
    const addSeg = (ip, i) => {
      const x0 = X(pts[ip * 2]);
      const y0 = Y(pts[ip * 2 + 1]);
      const x1 = X(pts[i * 2]);
      const y1 = Y(pts[i * 2 + 1]);
      const steps = i - ip;
      const sp = Math.hypot(pts[i * 2] - pts[ip * 2], pts[i * 2 + 1] - pts[ip * 2 + 1]) / steps;
      speeds[i] = sp;
      const blanked = debugVis.z && (debugVis.z[ip] <= 0 || debugVis.z[i] <= 0);
      if (blanked) {
        blankPath.moveTo(x0, y0);
        blankPath.lineTo(x1, y1);
        hasBlank = true;
      } else {
        const b = bucketOf(sp);
        paths[b].moveTo(x0, y0);
        paths[b].lineTo(x1, y1);
        allPath.moveTo(x0, y0);
        allPath.lineTo(x1, y1);
      }
    };
    let prev = 0;
    for (let i = decim; i < n; i += decim) {
      addSeg(prev, i);
      prev = i;
    }
    if (prev !== n - 1) addSeg(prev, n - 1);
    ctx.lineJoin = 'round';
    ctx.lineCap = 'round';
    ctx.setLineDash([]);
    // soft phosphor halo: one wider pass over the whole trace (no shadow blur)
    if (!state.playing) {
      ctx.strokeStyle = 'rgba(88, 255, 168, 0.10)';
      ctx.lineWidth = 3.4;
      ctx.shadowBlur = 0;
      ctx.stroke(allPath);
    }
    // crisp speed-coloured passes
    ctx.lineWidth = 1.3;
    for (let b = 0; b < BUCKETS; b++) {
      const midT = (b + 0.5) / BUCKETS;
      const repSpeed = Math.expm1(midT * Math.log1p(10)) / 90;
      ctx.strokeStyle = speedColor(repSpeed);
      ctx.stroke(paths[b]);
    }
    if (hasBlank) {
      ctx.strokeStyle = 'rgba(255, 180, 92, 0.28)';
      ctx.lineWidth = 0.8;
      ctx.setLineDash([2, 3]);
      ctx.stroke(blankPath);
      ctx.setLineDash([]);
    }

    // sample dots (subsampled, paused only), batched per speed bucket
    if (!state.playing) {
      const stride = Math.max(1, Math.floor(n / 110));
      for (let i = 0; i < n; i += stride) {
        const sp = speeds[i] || speeds[Math.max(1, i - 1)] || 0;
        const b = bucketOf(sp);
        const dx = X(pts[i * 2]);
        const dy = Y(pts[i * 2 + 1]);
        dotPaths[b].moveTo(dx + 1.4, dy);
        dotPaths[b].arc(dx, dy, 1.4, 0, Math.PI * 2);
      }
      for (let b = 0; b < BUCKETS; b++) {
        const midT = (b + 0.5) / BUCKETS;
        const repSpeed = Math.expm1(midT * Math.log1p(10)) / 90;
        ctx.fillStyle = speedColor(repSpeed);
        ctx.globalAlpha = 0.88;
        ctx.fill(dotPaths[b]);
      }
      ctx.globalAlpha = 1;
    }

    // seam (last → first)
    const seam = dbg.seamJump;
    const sWeight = Math.min(2.4, 1.0 + seam * 2.2);
    ctx.beginPath();
    ctx.moveTo(X(pts[(n - 1) * 2]), Y(pts[(n - 1) * 2 + 1]));
    ctx.lineTo(X(pts[0]), Y(pts[0 + 1]));
    ctx.strokeStyle = 'rgba(255, 180, 92, 0.78)';
    ctx.lineWidth = sWeight;
    ctx.setLineDash([4, 3]);
    ctx.shadowColor = 'rgba(255, 180, 92, 0.45)';
    ctx.shadowBlur = 5;
    ctx.stroke();
    ctx.setLineDash([]);
    ctx.shadowBlur = 0;

    // seam endpoints
    ctx.beginPath();
    ctx.arc(X(pts[(n - 1) * 2]), Y(pts[(n - 1) * 2 + 1]), 2.6, 0, Math.PI * 2);
    ctx.fillStyle = '#ffb45c';
    ctx.fill();
    ctx.beginPath();
    ctx.arc(X(pts[0]), Y(pts[1]), 2.6, 0, Math.PI * 2);
    ctx.fillStyle = '#ffb45c';
    ctx.fill();
    // seam label when there is room
    if (W > 230) {
      const mx = (X(pts[(n - 1) * 2]) + X(pts[0])) / 2;
      const my = (Y(pts[(n - 1) * 2 + 1]) + Y(pts[1])) / 2;
      ctx.font = '7.5px "JetBrains Mono", ui-monospace, monospace';
      ctx.fillStyle = 'rgba(255, 180, 92, 0.9)';
      ctx.fillText(`SEAM ${seam.toFixed(3)}`, Math.min(W - 84, Math.max(6, mx + 6)), Math.max(12, Math.min(H - 5, my - 5)));
    }

    // hover marker
    if (debugVis.hover >= 0 && debugVis.hover < n) {
      const hi = debugVis.hover;
      const hx = X(pts[hi * 2]);
      const hy = Y(pts[hi * 2 + 1]);
      ctx.beginPath();
      ctx.arc(hx, hy, 5, 0, Math.PI * 2);
      ctx.strokeStyle = '#d7fff0';
      ctx.lineWidth = 1.2;
      ctx.stroke();
      ctx.beginPath();
      ctx.moveTo(hx, pad);
      ctx.lineTo(hx, pad + side);
      ctx.moveTo(pad, hy);
      ctx.lineTo(pad + side, hy);
      ctx.strokeStyle = 'rgba(215, 255, 240, 0.3)';
      ctx.lineWidth = 0.8;
      ctx.stroke();
      ctx.beginPath();
      ctx.arc(hx, hy, 2, 0, Math.PI * 2);
      ctx.fillStyle = '#d7fff0';
      ctx.fill();
    }
  }

  function debugHover(ev) {
    const canvas = $('#debugCanvas');
    const tip = $('#debugTooltip');
    const rect = canvas.getBoundingClientRect();
    const mx = ev.clientX - rect.left;
    const my = ev.clientY - rect.top;
    if (!debugVis.pts) {
      tip.hidden = true;
      return;
    }
    const n = debugVis.n;
    const pts = debugVis.pts;
    const X = (x) => debugVis.cx + x * debugVis.scale;
    const Y = (y) => debugVis.cy + y * debugVis.scale;
    let best = -1;
    let bestD = 12 * 12;
    // coarse nearest search — 1600 samples is cheap, even per mousemove.
    for (let i = 0; i < n; i++) {
      const dx = X(pts[i * 2]) - mx;
      const dy = Y(pts[i * 2 + 1]) - my;
      const d = dx * dx + dy * dy;
      if (d < bestD) {
        bestD = d;
        best = i;
      }
    }
    if (best === debugVis.hover) {
      positionTip(mx, my, best);
      return;
    }
    debugVis.hover = best;
    drawDebug();
    if (best >= 0) {
      tip.hidden = false;
      tip.textContent = `s ${String(best).padStart(4, '0')}  x ${pts[best * 2].toFixed(3)}  y ${pts[best * 2 + 1].toFixed(3)}`;
      positionTip(mx, my, best);
    } else {
      tip.hidden = true;
    }
  }

  function positionTip(mx, my) {
    const tip = $('#debugTooltip');
    // Clamp against the canvas size drawDebug() already computed — no rect
    // read per mousemove. (The tooltip's own offsetWidth is still measured;
    // it is hover-only, not per frame.)
    const w = debugVis.cssW || debugVis.rectCssW || 180;
    const h = debugVis.cssH || debugVis.rectCssH || 180;
    const tw = tip.offsetWidth || 180;
    const tx = Math.max(6, Math.min(w - tw - 6, mx + 10));
    const ty = Math.max(6, Math.min(h - 28, my + 10));
    tip.style.left = `${tx}px`;
    tip.style.top = `${ty}px`;
  }

  // ───────────────────────────── status / errors ─────────────────────────────
  function truncateText(text, max) {
    const s = String(text == null ? '' : text).replace(/\s+/g, ' ').trim();
    if (s.length <= max) return s;
    return `${s.slice(0, Math.max(0, max - 1))}…`;
  }

  function setRunState(kind, label) {
    state.runKind = kind;
    state.runLabel = label;
    refreshRackStatus();
  }

  // Rack status strip text: the error message wins, then a transient note, then
  // the transport state. The 30 px plate footer is the only status surface on the
  // Rack (no pill, no banner).
  function refreshRackStatus() {
    const st = rackUi.status;
    if (!st) return;
    let msg;
    if (state.rackUiError) {
      msg = `ERROR · ${truncateText(state.rackUiError.msg, 46)}`;
    } else if (state.playing) {
      msg = `PLAYING · ${state.motion.loop} FR · LOOP ${state.loop ? 'ON' : 'OFF'}`;
    } else if (state.runKind === 'busy') {
      msg = `RENDERING · ${state.motion.loop} FR`;
    } else if (!sourceChosen()) {
      msg = 'READY · NO SOURCE';
    } else if (rackUi.lastNote) {
      msg = `READY · ${truncateText(rackUi.lastNote, 46)}`;
    } else {
      msg = `READY · LOOP ${state.loop ? 'ON' : 'OFF'} · ${state.motion.loop} FR`;
    }
    st.setMessage(msg);
  }

  function setRackNote(text) {
    const msg = String(text == null ? '' : text).trim();
    if (!msg) return;
    rackUi.lastNote = msg;
    if (rackUi.noteTimer) clearTimeout(rackUi.noteTimer);
    rackUi.noteTimer = setTimeout(() => {
      rackUi.noteTimer = 0;
      rackUi.lastNote = null;
      refreshRackStatus();
    }, 4000);
    refreshRackStatus();
  }

  // Rack errors are a red chip on the affected panel head plus the status strip
  // message — never a modal on the Rack. The shared banner is the SEQ/Stage error
  // path until those surfaces take over.
  function showError(msg, idOrPanel) {
    const text = String(msg);
    // Every error reaches the drawer's session log too (B47): banner-only paths used to
    // skip it. A repeat of the previous error (a per-frame preview error) is not re-logged.
    const logLine = text.slice(0, 90);
    const topLog = state.logs && state.logs[0];
    if (state.lastError !== text && !(topLog && topLog.err && topLog.line === logLine)) {
      pushLogError(text);
    }
    state.lastError = text;
    if (rackSurfaceVisible()) {
      const panel = (idOrPanel && /^[A-G]$/.test(String(idOrPanel)))
        ? String(idOrPanel)
        : panelForError(idOrPanel, text);
      if (state.rackUiError && state.rackUiError.panel !== panel) {
        setPanelError(state.rackUiError.panel, false);
      }
      state.rackUiError = { msg: text, panel };
      setPanelError(panel, true);
      if ($('#errorBanner')) $('#errorBanner').hidden = true;
      setRunState('error', 'ERROR');
      return;
    }
    $('#errorBanner').hidden = false;
    $('#errorMsg').textContent = text;
    setRunState('error', 'ERROR');
    refreshRackStatus();
  }

  function hideError() {
    if ($('#errorBanner')) $('#errorBanner').hidden = true;
    if (state.rackUiError) {
      setPanelError(state.rackUiError.panel, false);
      state.rackUiError = null;
      // The error note on the strip (set by the failing logUi) must not outlive the
      // red chip; the next frame/success restores the transport message.
      if (rackUi.noteTimer) {
        clearTimeout(rackUi.noteTimer);
        rackUi.noteTimer = 0;
      }
      rackUi.lastNote = null;
    }
    refreshRackStatus();
  }

  function logUi(msg) {
    setRackNote(msg);
  }

  // ───────────────────────────── shell chrome ─────────────────────────────
  // Context cell: the source name in Rack, the `.owb` name in SEQ.
  function sourceLabel() {
    if (state.sourceMode === 'file') {
      return state.filePath ? state.filePath.split(/[\\/]/).pop() : 'import file';
    }
    const text = String(state.text || '').replace(/\s+/g, ' ').trim();
    if (!text) return 'text';
    return `text — "${text.length > 24 ? `${text.slice(0, 23)}…` : text}"`;
  }

  // Rack status strip file/context cell: the source name (plus the project name when
  // one is loaded), and the tempo/frame-clock facts.
  function updateRackContext() {
    const st = rackUi.status;
    if (!st) return;
    let file;
    if (state.customGraph) {
      file = state.projectPath ? `${state.projectName} · custom` : 'custom graph';
    } else {
      const src = sourceLabel();
      file = (state.projectName && state.projectName !== 'untitled.owbproj')
        ? `${state.projectName} · ${src}`
        : src;
    }
    st.setFile(truncateText(file, 44));
    const samples = sampleBudget();
    st.setTempo(`120.0 BPM · 4/4 · ${samples} SMP/FRAME @ 96 KHZ`);
  }

  // `?` overlay: the keys that work today plus `?` / `D` / `Esc`, and the tagline.
  function helpOpen() {
    const ov = $('#helpOverlay');
    return Boolean(ov && !ov.hidden);
  }

  // A modal sheet owns Tab while it is open (B19): focus moves into the sheet when it
  // opens, Tab/Shift+Tab wrap inside it, and the opener regains focus when it closes.
  const sheetReturnFocus = new WeakMap();

  function sheetFocusables(root) {
    return $$('button, [href], input, select, textarea, [tabindex]:not([tabindex="-1"])', root)
      .filter((el) => !el.disabled && !el.hidden && !el.closest('[hidden]'));
  }

  function trapSheet(root) {
    if (!root || root.__sheetTrap) return;
    sheetReturnFocus.set(root, document.activeElement);
    const onKey = (e) => {
      if (e.key !== 'Tab') return;
      const items = sheetFocusables(root);
      if (!items.length) { e.preventDefault(); return; }
      const i = items.indexOf(document.activeElement);
      const next = e.shiftKey
        ? (i <= 0 ? items.length - 1 : i - 1)
        : (i < 0 || i >= items.length - 1 ? 0 : i + 1);
      e.preventDefault();
      items[next].focus();
    };
    root.__sheetTrap = onKey;
    root.addEventListener('keydown', onKey);
    const first = sheetFocusables(root)[0];
    if (first) first.focus();
  }

  function untrapSheet(root) {
    if (!root) return;
    if (root.__sheetTrap) {
      root.removeEventListener('keydown', root.__sheetTrap);
      root.__sheetTrap = null;
    }
    const back = sheetReturnFocus.get(root);
    sheetReturnFocus.delete(root);
    if (back && typeof back.focus === 'function' && document.contains(back)) back.focus();
  }

  function setHelpOverlay(open) {
    const ov = $('#helpOverlay');
    if (!ov) return;
    if (!open) untrapSheet(ov);
    ov.hidden = !open;
    if (open) trapSheet(ov);
  }

  // `D` drawer: every dev-only panel lives behind `D` as a collapsible section
  // (`devSecTimings` … `devSecShow`). Closed = nothing developer-only in the visible set.
  function setDevDrawer(open) {
    const drawer = $('#devDrawer');
    if (!drawer) return;
    drawerOpen = Boolean(open);
    drawer.hidden = !drawerOpen;
    for (const sel of ['#rackDevToggle', '#seqDevToggle']) {
      const el = $(sel);
      if (!el) continue;
      el.setAttribute('aria-expanded', drawerOpen ? 'true' : 'false');
      el.classList.toggle('is-on', drawerOpen);
    }
    if (drawerOpen) {
      renderCcBindings();
      // The debug pane was display:none: drop the cached size so drawDebug() re-measures
      // (the ResizeObserver's next entry then draws it).
      debugVis.rectCssW = 0;
      debugVis.rectCssH = 0;
      requestAnimationFrame(() => drawDebug());
      // The paused render that produced the last frame skipped the debug payload while
      // this drawer was closed: one refresh render fills the trace and the stats.
      if (state.booted && !state.playing && !(state.lastResp && state.lastResp.debug)) {
        scheduleRender(10);
      }
    }
  }

  // ───────────────────────────── controls wiring ─────────────────────────────
  function markRackChange(opts = {}) {
    if (!state.booted) return; // the registry seed runs before the first graph
    state.rackDirty = true;
    // A Rack edit on the oscillation bound from SEQ is a document edit: SEQ's re-entry
    // writes it back (`flushRackOscToSeq`).
    if (state.rackOsc) state.rackOsc.dirty = true;
    // The mixer ids never touch the graph: a gain/fader/law edit must not discard a
    // loaded custom graph the way a source/shape edit does.
    const mixOnly = typeof opts.id === 'string' && opts.id.startsWith('mix.');
    if (state.customGraph && !mixOnly) {
      state.customGraph = null;
      state.rackError = null;
      setProjectMode();
    }
    updateJsonPreview();
    const id = opts.id || 'source.text';
    if (!opts.policyOnly) noteParamEdit(id, { moving: Boolean(opts.moving) });
    scheduleRender(opts.delay != null ? opts.delay : 0);
  }

  function setProjectMode() {
    const custom = Boolean(state.customGraph);
    // The RACK/CUSTOM tag lives in the developer drawer's PROJECT FILE section.
    const tag = $('#projectModeTag');
    if (tag) tag.textContent = custom ? 'CUSTOM' : 'RACK';
    const side = $('#projectNameSide');
    if (side) side.textContent = state.projectName;
    const fact = $('#factPath');
    if (fact) fact.textContent = state.projectPath || 'not saved';
    updateJsonPreview(true);
    syncHeightControl();
    updateRackContext();
    updateRackFacts();
  }

  async function updateJsonPreview(force = false) {
    const el = $('#projectJson');
    if (!el) return;
    if (!force) {
      // The editor lives in a closed section of the hidden developer drawer: skip the
      // pretty-print + textarea write on every rack edit (the section's toggle refreshes
      // it on open, and the user may be typing into it).
      const sec = $('#devSecGraphJson');
      if (!drawerOpen || !sec || !sec.open) return;
      if (document.activeElement === el) return;
    }
    await refreshRackGraph();
    const g = state.customGraph || state.rackGraphObj;
    if (g) el.value = JSON.stringify(g, null, 2);
  }

  // Source Height is normalised away by a Fit node — Fit rescales the geometry into its
  // margin box whatever Height is, so the rendered frame does not change (#100). The
  // Height knob is hidden while Fit is in the graph and the printed note is shown.
  async function syncHeightControl() {
    await refreshRackGraph();
    const g = state.customGraph || state.rackGraphObj;
    const hasFit = Boolean(g && Array.isArray(g.nodes) && g.nodes.some((n) => n.kind === 'fit'));
    const row = $('#rackHeightRow');
    if (row) row.hidden = hasFit;
    const note = $('#rackSourceHeightNote');
    if (note) note.hidden = !hasFit;
    updateRackFacts();
  }

  // Chin legends on the CRT bezel: look · frame on the left, raster · profile ·
  // scope rate on the right. Written only on paused frames / transport moves.
  function updateChin(resp = state.lastShown || state.lastResp || null) {
    const res = resp && resp.resolution ? resp.resolution : state.preview.res;
    const profile = String(state.preview.profile || 'ideal-dc').toUpperCase();
    const fps = resp && Number.isFinite(Number(resp.scopeFps)) ? Number(resp.scopeFps) : (Number(state.preview.playFps) || 10);
    const look = state.preview.look === 'oracle' ? 'ORACLE' : 'P31';
    const total = Math.max(1, state.motion.loop || 1);
    const left = `RACK · ${look} · FRAME ${String(state.frame).padStart(3, '0')} / ${total - 1}`;
    const right = `${res}² · ${profile} · ${fps.toFixed(2)} HZ SCOPE`;
    if (rackUi.crt) {
      rackUi.crt.setChin(left, right);
    }
  }

  // One scope status line: resolution · profile · frame · rate (kept as the chin
  // legend on the plate).
  function updateScopeStatus(resp = state.lastShown || state.lastResp || null) {
    updateChin(resp);
  }

  // ─────────────────── registry-driven Rack ───────────────────
  // `param_registry()` supplies id/label/unit/min/max/default/step/class/discrete;
  // `get_params()` fills the rows and `set_param(id, value)` writes them. The values
  // that drive the render path are mirrored into `state` so loading a
  // `.owb`, the preview loop and export keep working exactly as before.

  // `scan.samples = 0` means "take the frame budget" (owb-graph's scan module), so the
  // request keeps the GUI's historical 1600-sample budget while the graph carries 0.
  function sampleBudget() {
    const n = Number(state.paramValues['scan.samples']);
    return n >= 1 ? Math.round(n) : FRAME_BUDGET;
  }

  function paramDomId(spec, prefix = '') {
    if (prefix) {
      const slug = spec.id.replace(/\./g, '-');
      return { input: `${prefix}Param-${slug}`, output: `${prefix}Param-${slug}-value` };
    }
    const stable = PARAM_DOM_ID[spec.id];
    if (stable) return { input: stable, output: `v${stable.slice(1)}` };
    const slug = spec.id.replace(/\./g, '-');
    return { input: `param-${slug}`, output: `param-${slug}-value` };
  }

  function paramLabel(spec) {
    return RACK_LABELS[spec.id] || spec.label;
  }

  const DISCRETE_LABELS = {
    solve: 'Solve (TSP)',
    hard_jump: 'Hard jump',
    z_blank: 'Z blank',
    time_weight: 'Time weight',
    'ideal-dc': 'Ideal DC',
  };

  function discreteLabel(name) {
    const key = String(name);
    if (DISCRETE_LABELS[key]) return DISCRETE_LABELS[key];
    return key
      .split('_')
      .map((part) => part.charAt(0).toUpperCase() + part.slice(1))
      .join(' ');
  }

  function paramDecimals(step) {
    if (!Number.isFinite(step) || step <= 0) return 2;
    if (step >= 1) return 0;
    return Math.min(4, Math.ceil(-Math.log10(step)));
  }

  function formatParamValue(spec, value) {
    if (spec.discrete && spec.discrete.length) {
      const i = Math.max(0, Math.min(spec.discrete.length - 1, Math.round(Number(value))));
      return discreteLabel(spec.discrete[i]);
    }
    const v = Number(value);
    if (!Number.isFinite(v)) return '—';
    if (spec.id === 'scan.samples' && v < 1) return 'auto';
    const n = v.toFixed(paramDecimals(spec.step));
    if (spec.unit === 'deg') return `${n}°`;
    if (!spec.unit) return n;
    return `${n} ${spec.unit}`;
  }

  function setControlValue(spec, el, out, value) {
    if (!el) return;
    if (spec.discrete && spec.discrete.length) {
      const i = Math.max(0, Math.min(spec.discrete.length - 1, Math.round(Number(value))));
      el.value = String(i);
    } else {
      el.value = String(value);
    }
    if (out) out.textContent = formatParamValue(spec, value);
  }

  function setParamUiValue(spec, value) {
    // A live CC echo owns the displayed value while its controller is moving: the
    // registry store (`state.paramValues`) keeps the document value, so nothing here
    // bakes the transient CC value in (an unbind, or any later edit request, sees the
    // document value again).
    const echo = ccUi.echo[spec.id];
    const shown = echo != null && Number.isFinite(Number(echo)) ? Number(echo) : value;
    syncStaticControl(spec, shown);
    const controls = paramControls.get(spec.id);
    if (controls) for (const { el, out } of controls) setControlValue(spec, el, out, shown);
    const pc = plateControls.get(spec.id);
    if (pc) {
      // Store/reply values are authoritative: show them without re-snapping to spec.step
      // (the knob snaps user input, not a backend reply — Shift fine steps used to snap
      // back to the step grid here).
      if (pc.kind === 'knob') pc.handle.setValue(Number(shown), { raw: true });
      else if (pc.kind === 'switch') pc.handle.setIndex(discreteIndex(spec, shown));
    }
    updateRackFacts();
  }

  function applyParamValues(values) {
    for (const [id, value] of Object.entries(values || {})) {
      const spec = paramSpecs.get(id);
      if (spec) setParamUiValue(spec, value);
    }
  }

  // Static Rack/Settings controls for the four registry screen params (`look.kind`,
  // `profile.kind`, `render.raster`, `render.preview_fps`) plus the Warp aliases:
  // they are views over the parameter store, never a side channel (C4/C5/J6/J7).
  const RASTER_TAGS = { '256': ' · fast', '384': ' · live', '512': ' · fine', '768': ' · max' };

  function discreteIndex(spec, value) {
    if (!spec || !spec.discrete || !spec.discrete.length) return 0;
    const n = Number(value);
    const i = Number.isFinite(n) ? Math.round(n) : Number(spec.default) || 0;
    return Math.max(0, Math.min(spec.discrete.length - 1, i));
  }

  function setSelectOption(sel, value, label) {
    if (!sel) return;
    if (setSelectValue(sel, value)) return;
    const opt = document.createElement('option');
    opt.value = String(value);
    opt.textContent = label != null ? label : String(value);
    sel.appendChild(opt);
    sel.value = String(value);
  }

  function syncStaticControl(spec, value) {
    if (!spec) return;
    switch (spec.id) {
      case 'look.kind': {
        const idx = discreteIndex(spec, value);
        const name = (spec.discrete && spec.discrete[idx]) || 'scope';
        state.preview.look = name;
        $$('#lookTabs button').forEach((b) => b.classList.toggle('active', b.dataset.look === name));
        setText('#lookTag', name.toUpperCase());
        setText('#factComposite', name === 'oracle' ? 'grayscale oracle' : 'photoreal RGB');
        updateScopeStatus();
        break;
      }
      case 'profile.kind': {
        const idx = discreteIndex(spec, value);
        const name = (spec.discrete && spec.discrete[idx]) || 'ideal-dc';
        state.preview.profile = name;
        setSelectOption($('#selProfile'), name);
        updateProfileCard();
        updateScopeStatus();
        break;
      }
      case 'render.raster': {
        const idx = discreteIndex(spec, value);
        const name = (spec.discrete && spec.discrete[idx]) || '512';
        const res = Number(name) || 512;
        state.preview.res = res;
        setSelectValue($('#settingsPreviewRes'), String(res));
        updateScopeStatus();
        // Thumbnails are keyed on the raster: rebuild the visible page so the rail asks
        // for its cues at the new raster (issue #22).
        if (state.workbench && wbp().doc) updateSeqRail(wbp().doc);
        break;
      }
      case 'render.preview_fps': {
        const fps = Number(value);
        const shown = Number.isFinite(fps) ? Math.round(fps) : 10;
        state.preview.playFps = shown;
        const dlg = $('#settingsPreviewFps');
        if (dlg && document.activeElement !== dlg) dlg.value = String(shown);
        setText('#settingsPreviewFpsValue', String(shown));
        break;
      }
      case 'motion.preset':
        syncMotionRows();
        break;
      default:
        break;
    }
    updateSeqFacts();
  }

  // `motion.preset = off` (the registry default) makes the motion amplitude, period and
  // phase inert: disable those rows while no preset is driving them instead of leaving
  // sliders that change nothing.
  function syncMotionRows() {
    const spec = paramSpecs.get('motion.preset');
    const idx = discreteIndex(spec, state.paramValues['motion.preset']);
    const name = (spec && spec.discrete && spec.discrete[idx]) || 'off';
    const off = name === 'off';
    for (const id of ['motion.amp', 'motion.period_beats', 'motion.phase']) {
      for (const { el } of paramControls.get(id) || []) {
        el.disabled = off;
        const row = el.closest('.param-row');
        if (row) row.title = off ? 'Motion preset is Off — pick a preset to use this' : '';
      }
      const pc = plateControls.get(id);
      if (pc && typeof pc.handle.setDisabled === 'function') {
        pc.handle.setDisabled(off);
        pc.handle.el.title = off ? 'Motion preset is Off — pick a preset to use this' : '';
      }
    }
  }

  // Bounds and option lists for the static controls come from the registry specs.
  function configureStaticParamControls() {
    const fpsSpec = paramSpecs.get('render.preview_fps');
    const fpsEl = $('#settingsPreviewFps');
    if (fpsSpec && fpsEl) {
      fpsEl.min = String(fpsSpec.min);
      fpsEl.max = String(fpsSpec.max);
      fpsEl.step = String(fpsSpec.step);
    }
    const rasterSpec = paramSpecs.get('render.raster');
    const names = rasterSpec && Array.isArray(rasterSpec.discrete) && rasterSpec.discrete.length
      ? rasterSpec.discrete
      : ['256', '384', '448', '512', '640', '768'];
    const el = $('#settingsPreviewRes');
    if (el) {
      el.innerHTML = '';
      for (const name of names) {
        const opt = document.createElement('option');
        opt.value = String(name);
        opt.textContent = `${name}²${RASTER_TAGS[String(name)] || ''}`;
        el.appendChild(opt);
      }
    }
  }

  // Raster options in the registry's discrete order, and the nearest available choice
  // for a persisted value the registry does not expose (e.g. an old 1024 settings file).
  function rasterNames() {
    const spec = paramSpecs.get('render.raster');
    return spec && Array.isArray(spec.discrete) && spec.discrete.length
      ? spec.discrete.map(Number)
      : [256, 384, 448, 512, 640, 768];
  }

  function rasterIndexFor(value) {
    const names = rasterNames();
    const v = Number(value);
    if (!Number.isFinite(v)) {
      const spec = paramSpecs.get('render.raster');
      return Math.max(0, Math.min(names.length - 1, spec ? Number(spec.default) || 0 : 3));
    }
    let best = 0;
    for (let i = 1; i < names.length; i++) {
      if (Math.abs(names[i] - v) < Math.abs(names[best] - v)) best = i;
    }
    return best;
  }

  function fpsBounds() {
    const spec = paramSpecs.get('render.preview_fps');
    const min = spec && Number.isFinite(Number(spec.min)) ? Number(spec.min) : 1;
    const max = spec && Number.isFinite(Number(spec.max)) ? Number(spec.max) : 60;
    const step = spec && Number(spec.step) > 0 ? Number(spec.step) : 1;
    return { min, max, step };
  }

  function clampPreviewFps(value) {
    const b = fpsBounds();
    const n = Number(value);
    if (!Number.isFinite(n)) return Math.min(b.max, Math.max(b.min, 10));
    const stepped = Math.round((n - b.min) / b.step) * b.step + b.min;
    return Math.max(b.min, Math.min(b.max, stepped));
  }

  function buildParamRow(spec, opts = {}) {
    const dom = paramDomId(spec, opts.prefix || '');
    const row = document.createElement('div');
    row.className = 'row gap param-row';
    row.dataset.paramId = spec.id;
    row.dataset.paramClass = spec.class;

    const label = document.createElement('label');
    label.className = 'mini-label';
    label.htmlFor = dom.input;
    label.textContent = paramLabel(spec);
    row.appendChild(label);

    let el;
    let out = null;
    if (spec.discrete && spec.discrete.length) {
      el = document.createElement('select');
      el.className = 'select';
      el.id = dom.input;
      for (let i = 0; i < spec.discrete.length; i++) {
        const opt = document.createElement('option');
        opt.value = String(i);
        opt.textContent = discreteLabel(spec.discrete[i]);
        el.appendChild(opt);
      }
    } else {
      el = document.createElement('input');
      el.type = 'range';
      el.id = dom.input;
      el.min = String(spec.min);
      el.max = String(spec.max);
      el.step = String(spec.step);
      out = document.createElement('output');
      out.className = 'val';
      out.id = dom.output;
      out.htmlFor = dom.input;
    }
    row.appendChild(el);
    if (out) row.appendChild(out);

    if (opts.register === false) {
      // Show scene rows: not part of the Rack's `paramControls` set (a `set_param`
      // reply must not overwrite the selected cue's own values), and the caller
      // supplies the binding.
      setControlValue(spec, el, out, opts.value !== undefined ? opts.value : spec.default);
    } else {
      if (!paramControls.has(spec.id)) paramControls.set(spec.id, []);
      const entry = { spec, el, out };
      paramControls.get(spec.id).push(entry);
      setParamUiValue(spec, spec.default); // start at the spec default; get_params overrides
    }
    if (typeof opts.onInput === 'function') {
      el.addEventListener(spec.discrete ? 'change' : 'input', () => {
        opts.onInput(spec, Number(el.value), el, out);
      });
    } else {
      bindParamControl(spec, el);
    }
    return row;
  }

  // ─────────────────── plate widgets ───────────────────
  const RACK_PLATE_LABELS = {
    'source.height': 'Height',
    'fit.margin': 'Fit margin',
    'xform.rz': 'Rotate',
    'xform.rx': 'Rotate X',
    'xform.ry': 'Rotate Y',
    'xform.sx': 'Scale X',
    'xform.sy': 'Scale Y',
    'xform.sz': 'Scale Z',
    'xform.tz': 'Trans Z',
    'xform.tx': 'Offset X',
    'xform.ty': 'Offset Y',
    'xform.sh_xy': 'Shear XY',
    'xform.sh_xz': 'Shear XZ',
    'xform.sh_yz': 'Shear YZ',
    'warp.amount': 'Warp',
    'warp.kind': 'Kind',
    'warp.axis': 'Axis',
    'hatch.spacing': 'Hatch',
    'hatch.angle_deg': 'Hatch angle',
    'resample.max_step': 'Resample',
    'motion.preset': 'Preset',
    'motion.amp': 'Amount',
    'motion.period_beats': 'Period',
    'motion.loop': 'Loop',
    'motion.phase': 'Phase',
    'select.group': 'Group',
    'scan.order': 'Order',
    'scan.budget': 'Budget',
    'scan.samples': 'Samples',
    'scan.blank_samples': 'Blank smp',
    'cam.mode': 'Camera',
    'cam.yaw': 'Yaw',
    'cam.pitch': 'Pitch',
    'cam.dist': 'Distance',
    'cam.fov': 'FOV',
    'cam.ortho_h': 'Ortho H',
    'look.exposure': 'Exposure',
    'look.bloom': 'Bloom',
    'look.halo': 'Halation',
    'look.persistence': 'Persistence',
    'mix.gain_a': 'A gain',
    'mix.gain_b': 'B gain',
    'mix.xfade': 'Crossfade',
    'mix.law': 'Law',
  };

  // Switch scale / LCD labels: registry values stay underscore-free in the window
  // where the design prints spaces (`TIME WEIGHT`), and keep the preset's `SPIN_Z`.
  function rackDiscreteLabel(id, name) {
    const raw = String(name == null ? '' : name);
    if (id === 'scan.budget' || id === 'mix.law') return raw.replace(/_/g, ' ').toUpperCase();
    return raw.toUpperCase();
  }

  function paramValueOf(spec) {
    // The live CC echo wins for display (see `applyCcEcho`); the store keeps the
    // document value.
    const echo = ccUi.echo[spec.id];
    const raw = echo != null && Number.isFinite(Number(echo)) ? echo : state.paramValues[spec.id];
    return Number.isFinite(Number(raw)) ? Number(raw) : Number(spec.default);
  }

  function rackNumberText(spec, value) {
    if (!spec) return '—';
    const n = Number(value);
    if (!Number.isFinite(n)) return '—';
    if (spec.id === 'scan.samples' && n < 1) return 'AUTO';
    if ((spec.id === 'mix.gain_a' || spec.id === 'mix.gain_b') && n <= -59.999) return 'off';
    const decimals = paramDecimals(spec.step);
    let s = n.toFixed(decimals);
    // Keep the design's two-decimal plate values (0.05, 0.01) without throwing away
    // real precision when a finer value is dialled in.
    if (decimals > 2 && s.includes('.')) {
      while (s.length - s.indexOf('.') - 1 > 2 && s.endsWith('0')) s = s.slice(0, -1);
      const dot = s.indexOf('.');
      while (s.length - dot - 1 < 2) s += '0';
    }
    return s;
  }

  function rackKnobUnit(spec) {
    if (!spec || !spec.unit) return '';
    if (spec.unit === 'deg' || spec.unit === 'smp') return '';
    return spec.unit;
  }

  function rackKnobFormat(spec) {
    return (v) => {
      const s = rackNumberText(spec, v);
      return spec.unit === 'deg' ? `${s}°` : s;
    };
  }

  function rackValueText(spec, value) {
    if (spec.discrete && spec.discrete.length) {
      const i = discreteIndex(spec, value);
      return rackDiscreteLabel(spec.id, spec.discrete[i]);
    }
    const s = rackNumberText(spec, value);
    if (spec.unit === 'deg') return `${s}°`;
    const u = rackKnobUnit(spec);
    return u ? `${s} ${u}` : s;
  }

  // Parse a typed LCD value back into a registry value. Same contract as the plate knob
  // (docs/gui.md "Knob contract"): the shared OWBPlate.parseNumber parses the whole text
  // (`12abc` is refused, a single comma is the decimal point), the snap grid is anchored
  // at the spec default, then the value is clamped — it used to truncate trailing junk
  // and snap on a grid anchored at `min`.
  function parseParamText(spec, raw) {
    const text = String(raw == null ? '' : raw).trim();
    if (!text) return null;
    if (spec.discrete && spec.discrete.length) {
      const want = text.toLowerCase().replace(/[\s-]+/g, '_');
      for (let i = 0; i < spec.discrete.length; i++) {
        const name = String(spec.discrete[i]);
        if (name.toLowerCase() === want || name.toLowerCase() === text.toLowerCase()) return i;
      }
      const n = Number(text);
      if (Number.isFinite(n)) {
        const idx = Math.round(n);
        if (idx >= 0 && idx < spec.discrete.length) return idx;
      }
      return null;
    }
    const parse = window.OWBPlate && window.OWBPlate.parseNumber;
    const parsed = typeof parse === 'function' ? parse(text) : null;
    if (parsed === null) return null;
    const min = Number(spec.min);
    const max = Number(spec.max);
    const step = Number(spec.step) > 0 ? Number(spec.step) : 0.01;
    const dflt = Number(spec.default);
    const base = Number.isFinite(dflt) ? Math.max(min, Math.min(max, dflt)) : min;
    let v = Math.max(min, Math.min(max, parsed));
    v = base + Math.round((v - base) / step) * step;
    v = Math.max(min, Math.min(max, v));
    return Number(v.toFixed(paramDecimals(step)));
  }

  // ── one coalesced set_param flush per animation frame ──
  // pointermove emits many onInput calls; keep only the newest value per id and flush
  // the dirty map once on requestAnimationFrame. A 120 Hz drag is ~60 writes/s.
  function queueParamWrite(spec, raw, opts = {}) {
    if (!spec) return;
    paramWriteQueue.set(spec.id, { spec, raw, opts: Object.assign({}, opts) });
    if (!paramFlushRaf) {
      paramFlushRaf = requestAnimationFrame(() => {
        paramFlushRaf = 0;
        flushParamWrites();
      });
    }
  }

  function flushParamWrites() {
    if (!paramWriteQueue.size) return;
    const batch = Array.from(paramWriteQueue.values());
    paramWriteQueue.clear();
    for (const item of batch) writeParam(item.spec, item.raw, item.opts);
  }

  // ── LCD: last-touched control, idle frame counter, typed edits ──
  function showLcdParam(spec, value) {
    const lcd = rackUi.lcd;
    if (!lcd) return;
    rackUi.lcdIdle = false;
    if (rackUi.lcdIdleTimer) clearTimeout(rackUi.lcdIdleTimer);
    lcd.setKey(String(spec.id).toUpperCase());
    lcd.setValue(rackValueText(spec, value));
    lcd.setRight('');
    rackUi.lcdIdleTimer = setTimeout(() => {
      rackUi.lcdIdleTimer = 0;
      rackUi.lcdIdle = true;
      updateRackLcdFrame();
    }, 3000);
  }

  function updateRackLcdFrame() {
    const lcd = rackUi.lcd;
    if (!lcd || lcd.isEditing()) return;
    const total = Math.max(0, (state.motion.loop || 1) - 1);
    lcd.setKey('FRAME');
    lcd.setValue(`${String(state.frame).padStart(3, '0')} / ${String(total).padStart(3, '0')}`);
    lcd.setRight(truncateText(`${state.preview.res}² · ${String(state.preview.profile || 'ideal-dc').toUpperCase()}`, 22));
  }

  function commitParamText(spec, raw, handle) {
    const next = parseParamText(spec, raw);
    if (next === null) {
      if (handle) handle.setValue(paramValueOf(spec));
      return false;
    }
    if (handle) handle.setValue(next);
    state.lcdTarget = { kind: 'param', id: spec.id, spec };
    showLcdParam(spec, next);
    queueParamWrite(spec, next, { moving: false, source: 'lcd' });
    noteParamCommit(spec.id);
    return false;
  }

  function openLcdEditor() {
    const lcd = rackUi.lcd;
    if (!lcd || lcd.isEditing()) return;
    if (state.lcdTarget && state.lcdTarget.kind === 'param') {
      const spec = paramSpecs.get(state.lcdTarget.id);
      if (spec) {
        const value = paramValueOf(spec);
        state.lcdTarget = { kind: 'param', id: spec.id, spec };
        showLcdParam(spec, value);
        const initial = spec.discrete
          ? String(spec.discrete[discreteIndex(spec, value)])
          : rackNumberText(spec, value);
        lcd.typeValue({
          initial,
          onCommit: (raw) => commitParamText(spec, raw, plateControls.get(spec.id)?.handle),
        });
        return;
      }
    }
    openSourceTextEditor();
  }

  function openSourceTextEditor() {
    if (state.sourceMode !== 'text') {
      logUi('switch Source to Text to edit the glyph');
      return;
    }
    const lcd = rackUi.lcd;
    if (!lcd || lcd.isEditing()) return;
    state.lcdTarget = { kind: 'text' };
    lcd.setKey('SOURCE.TEXT');
    lcd.setValue(String(state.text || '') || '—');
    lcd.setRight('max 80');
    lcd.typeValue({
      initial: String(state.text || ''),
      onCommit: (raw) => {
        const next = String(raw == null ? '' : raw).replace(/[\r\n\t]+/g, ' ').slice(0, 80);
        state.text = next;
        lcd.setKey('SOURCE.TEXT');
        lcd.setValue(next || '—');
        lcd.setRight('max 80');
        updateRackFacts();
        syncSourceUi();
        handleSourceEdited();
        return false;
      },
    });
  }

  // ── Rack printed facts / status file / audio line ──
  function updateRackFacts() {
    if (!paramSpecs || !paramSpecs.size) return;
    const val = (id) => {
      const spec = paramSpecs.get(id);
      return spec ? paramValueOf(spec) : 0;
    };
    const rawDiscrete = (id) => {
      const spec = paramSpecs.get(id);
      if (!spec || !spec.discrete) return '—';
      const i = discreteIndex(spec, val(id));
      return String(spec.discrete[i] == null ? '—' : spec.discrete[i]);
    };
    const glyph = $('#rackGlyphValue');
    if (glyph) {
      const text = state.sourceMode === 'file'
        ? (state.filePath ? state.filePath.split(/[\\/]/).pop() : '—')
        : (String(state.text || '').trim() || '—');
      const shown = truncateText(text, 20);
      if (glyph.textContent !== shown) glyph.textContent = shown;
    }
    const hSpec = paramSpecs.get('source.height');
    if (hSpec) setText('#rackSourceHeightNote', `SOURCE.HEIGHT ${rackNumberText(hSpec, val('source.height'))} — HIDDEN BY FIT NODE`);
    const rx = paramSpecs.get('xform.rx');
    const ry = paramSpecs.get('xform.ry');
    const rz = paramSpecs.get('xform.rz');
    if (rx && ry && rz) {
      setText('#rack3dVals', `Rx ${rackNumberText(rx, val('xform.rx'))}° · Ry ${rackNumberText(ry, val('xform.ry'))}° · Rz ${rackNumberText(rz, val('xform.rz'))}°`);
    }
    if (paramSpecs.get('cam.mode')) setText('#rack3dCam', `CAM ${rawDiscrete('cam.mode').toUpperCase()}`);
    const phase = paramSpecs.get('motion.phase');
    if (phase) setText('#rackMotionNote', `PERIOD IN BEATS · PHASE ${rackNumberText(phase, val('motion.phase'))}`);

    setText('#rackFactLook', rawDiscrete('look.kind'));
    setText('#rackFactProfile', rawDiscrete('profile.kind'));
    const rasterSpec = paramSpecs.get('render.raster');
    if (rasterSpec) {
      const raw = rawDiscrete('render.raster');
      setText('#rackFactRaster', `${raw}²`);
      setText('#rackFactRasterSize', `${raw} × ${raw}`);
    }
    if (paramSpecs.get('render.preview_fps')) setText('#rackFactFps', String(Math.round(val('render.preview_fps'))));
    setText('#rackFactBlanking', rawDiscrete('scan.blanking'));

    const samples = sampleBudget();
    setText('#rackFactFrameClock', `${samples} smp @ 96 kHz`);
    setText('#rackFactSignalCount', `${state.registryCounts.signal} signal params`);
    setText('#rackFactScreenCount', `${state.registryCounts.screen} screen params`);
    const loopSpec = paramSpecs.get('motion.loop');
    const loop = Math.max(1, Math.round(loopSpec ? val('motion.loop') : (state.motion.loop || 1)));
    setText('#rackFactLoop', `${(loop * samples / 96000).toFixed(3)} s · ${loop} fr`);
    updateRackAudioLine();
    updateMixReadout();
    syncRenderMixerLine();
    updateRackContext();
    refreshRackStatus();
  }

  // ── source mode / empty state ──
  function syncSourceUi() {
    const isFile = state.sourceMode === 'file';
    if (rackUi.sourceRocker) rackUi.sourceRocker.setValue(isFile ? 'FILE' : 'TEXT');
    const glyph = $('#rackGlyphSlot');
    if (glyph) glyph.hidden = isFile;
    const fileBox = $('#rackFileSource');
    if (fileBox) fileBox.hidden = !isFile;
    const empty = !sourceChosen();
    const note = $('#rackSourceEmptyNote');
    if (note) note.hidden = !empty;
    updateRackFacts();
  }

  function updateRackEmptyState() {
    const empty = !sourceChosen();
    const screen = $('#scopeScreen');
    if (screen) screen.classList.toggle('is-empty', empty);
    const play = $('#btnPlay');
    if (play) {
      play.disabled = empty;
      play.title = empty ? 'No source — pick Text or File' : 'Play / pause (Space)';
    }
    const note = $('#rackSourceEmptyNote');
    if (note) note.hidden = !empty;
  }

  function handleSourceEdited() {
    updateRackEmptyState();
    if (!state.booted) return;
    if (sourceChosen()) {
      markRackChange({ id: 'source.text' });
    } else {
      clearExactTimer();
      editState.fastSeekWanted = false;
      editState.exactPending = false;
      editState.fastSeekShown = false;
      updateRackSeekTag();
      if (state.playing) stopPlay(false);
      stopPreview();
      setRunState('ready', 'READY');
      updateRackStatusEmpty();
      updateTransport();
    }
  }

  function updateRackStatusEmpty() {
    if (rackUi.status) rackUi.status.setMessage('READY · NO SOURCE');
  }

  // ── G Mixer: source state, law coefficients, gating ──
  // The four registry values live in `paramValues`; `state.mix` holds the document
  // fields (source, path, device, mute). The crossfade read-out is the selected
  // law's (a, b) pair at the fader position — the law made visible.
  function mixLawName() {
    const spec = paramSpecs.get('mix.law');
    if (!spec || !spec.discrete || !spec.discrete.length) return 'smooth';
    const idx = discreteIndex(spec, state.paramValues['mix.law']);
    const name = String(spec.discrete[idx] || 'smooth');
    return name === 'linear' || name === 'equal_power' ? name : 'smooth';
  }

  function mixFaderPair(law, x) {
    let t = Number(x);
    if (!Number.isFinite(t)) t = 0;
    t = Math.max(0, Math.min(1, t));
    if (law === 'linear') return { a: 1 - t, b: t };
    if (law === 'equal_power') {
      return { a: Math.cos((t * Math.PI) / 2), b: Math.sin((t * Math.PI) / 2) };
    }
    const s = t * t * (3 - 2 * t);
    return { a: 1 - s, b: s };
  }

  // dB → linear gain with the −60 dB off detent (`docs/rack-mixer.md` §1).
  function mixDbToGain(db) {
    const v = Number(db);
    if (!Number.isFinite(v) || v <= -60) return 0;
    return Math.pow(10, v / 20);
  }

  // The `RenderRequest` mixer fields for the Rack preview/render snapshot: channel A's
  // gain pair (`mixShape`), channel B's (`mixMusic`) and the bed path (`music`). A stream
  // source carries channel A's gain with no bed: the paused preview stays channel A only
  // (there is no deterministic slice of a live capture), and while the play thread runs
  // with `liveFrames` the preview thread draws the thread's last mixed `xy` instead.
  // `mixFrame` stays unset so the engine reads the bed at the request's own frame and a
  // playing loop advances in step; mute sends zero pairs and no bed, which the tube
  // draws as the flat trace.
  function mixPreviewFields() {
    const mix = state.mix || { source: 'none', path: '', device: '', mute: false };
    // Channel B is present for a file bed and for a capture stream alike: channel A's
    // gain carries the fader's `a` (the law made visible) for every source, and the
    // bed is summed only when a file is attached.
    const hasB = mix.source === 'file' || mix.source === 'stream';
    const pair = mixFaderPair(mixLawName(), paramNumber('mix.xfade', 0));
    const gA = mixDbToGain(paramNumber('mix.gain_a', 0));
    const gB = mixDbToGain(paramNumber('mix.gain_b', 0));
    const hasBed = !mix.mute && mix.source === 'file' && Boolean(mix.path);
    // With no channel B the fader has nothing to cross to: channel A plays at its own
    // gain, exactly as `owb_dsp::mix::rack_gains` computes it.
    const a = hasB ? pair.a : 1;
    const fields = {
      mixShape: mix.mute ? [0, 0] : [gA * a, gA * a],
      mixMusic: mix.mute || !hasBed ? [0, 0] : [gB * pair.b, gB * pair.b],
    };
    if (hasBed) fields.music = mix.path;
    return fields;
  }

  function updateMixReadout() {
    const el = $('#rackMixXfadeRead');
    if (!el) return;
    const pair = mixFaderPair(mixLawName(), paramNumber('mix.xfade', 0));
    const text = `A ${pair.a.toFixed(3)} · B ${pair.b.toFixed(3)}`;
    if (el.textContent !== text) el.textContent = text;
  }

  // ── G Mixer: audio input devices (`audio_inputs`) and the STREAM source ──
  function mixInputsAvailable() {
    return Array.isArray(state.mixInputs) && state.mixInputs.length > 0;
  }

  function mixDeviceLabel(dev) {
    if (!dev) return '';
    const parts = [dev.name || dev.id];
    if (dev.kind === 'loopback') parts.push('loopback');
    if (dev.isDefault) parts.push('default');
    return parts.join(' · ');
  }

  // The channel-B source rocker: OFF | FILE, plus STREAM only when the host reports a
  // capture device (`audio_inputs`). Rebuilt when that availability changes.
  function buildMixSourceRocker() {
    const P = window.OWBPlate;
    const host = $('#rackMixSource');
    if (!P || !host) return;
    host.innerHTML = '';
    const options = mixInputsAvailable() ? ['OFF', 'FILE', 'STREAM'] : ['OFF', 'FILE'];
    const raw = state.mix.source;
    const value = raw === 'file' ? 'FILE'
      : (raw === 'stream' && mixInputsAvailable() ? 'STREAM' : 'OFF');
    const mr = P.rocker({
      id: 'mix.source',
      label: 'Channel B source',
      options,
      value,
      onChange: (v) => setMixSource(v === 'FILE' ? 'file' : (v === 'STREAM' ? 'stream' : 'none')),
    });
    mr.el.id = 'rackMixSourceRocker';
    host.appendChild(mr.el);
    rackUi.mixSource = mr;
  }

  // Fill `#rackMixDevice` from `state.mixInputs`: `default input` plus every device;
  // a saved device id that is not on this host stays listed as `not found` so the
  // selection survives (the backend falls back to the default input with a note, D7).
  function syncMixDeviceOptions() {
    const sel = $('#rackMixDevice');
    if (!sel) return;
    const want = (state.mix && state.mix.device) || '';
    const sig = `${want}|${(state.mixInputs || []).map((d) => `${d.id}:${d.name}:${d.kind}:${d.isDefault ? 1 : 0}`).join(',')}`;
    if (sel.dataset.sig === sig) return;
    sel.dataset.sig = sig;
    sel.innerHTML = '';
    const dflt = document.createElement('option');
    dflt.value = '';
    dflt.textContent = 'default input';
    sel.appendChild(dflt);
    let found = want === '';
    for (const dev of state.mixInputs || []) {
      const opt = document.createElement('option');
      opt.value = dev.id;
      opt.textContent = mixDeviceLabel(dev);
      sel.appendChild(opt);
      if (dev.id === want) found = true;
    }
    if (want && !found) {
      const opt = document.createElement('option');
      opt.value = want;
      opt.textContent = `${want} · not found`;
      sel.appendChild(opt);
    }
    sel.value = want;
  }

  // `#rackMixStreamStat`: the capture status while streaming (device rate/channels,
  // buffer fill, dropout count) or the D7 fallback / stream error note.
  function updateMixStreamStat() {
    const el = $('#rackMixStreamStat');
    if (!el) return;
    const mix = state.mix || { source: 'none' };
    const base = 'input stream — not sample-locked to the DAW';
    let text = base;
    let warn = false;
    if (mix.source === 'stream' && state.rackPlay && state.rackPlay.status) {
      const m = state.rackPlay.status.mix;
      if (m && m.source === 'stream') {
        if (m.deviceNote) {
          text = String(m.deviceNote);
          warn = true;
        } else if (m.deviceRate) {
          const rate = Number(m.deviceRate) || 0;
          const khz = rate / 1000;
          const ch = Number(m.deviceChannels) || 0;
          const buf = Number(m.bufferedMs) || 0;
          const drops = (Number(m.underruns) || 0) + (Number(m.overruns) || 0);
          const rateText = Number.isInteger(khz) ? String(khz) : khz.toFixed(1);
          text = `${rateText} kHz · ${ch} ch · ${buf.toFixed(0)} ms buffer · dropouts ${drops}`;
        }
      }
    }
    if (el.textContent !== text) el.textContent = text;
    el.classList.toggle('is-warn', warn);
  }

  // Fetch the host's audio input devices (`audio_inputs`); `[]` on a host that reports
  // none or cannot enumerate — the STREAM source stays hidden then.
  async function loadMixInputs(quiet = true) {
    try {
      const list = await invoke('audio_inputs');
      state.mixInputs = Array.isArray(list) ? list.filter((d) => d && d.id) : [];
      state.mixInputsError = null;
    } catch (err) {
      state.mixInputs = [];
      state.mixInputsError = errText(err);
    }
    state.mixInputsLoaded = true;
    if (state.mixInputsError && !quiet) logUi(`audio inputs failed \u2014 ${state.mixInputsError}`);
    if (state.mix.source === 'stream' && !mixInputsAvailable()) {
      // No capture device on this host: the STREAM source cannot be offered.
      state.mix.source = 'none';
      afterMixChanged();
    }
    if (rackUi.mixSource && $('#rackMixSource')) buildMixSourceRocker();
    syncMixUi();
  }

  function syncMixUi() {
    const mix = state.mix || { source: 'none', path: '', device: '', mute: false };
    if (mix.source === 'stream' && state.mixInputsLoaded && !mixInputsAvailable()) {
      // The host has no capture device: STREAM cannot be offered (a document that
      // names it keeps its path/device, but the source falls back to off).
      mix.source = 'none';
    }
    if (rackUi.mixSource) {
      rackUi.mixSource.setValue(mix.source === 'file' ? 'FILE'
        : (mix.source === 'stream' ? 'STREAM' : 'OFF'));
    }
    const fileRow = $('#rackMixFileRow');
    if (fileRow) fileRow.hidden = mix.source !== 'file';
    const streamRow = $('#rackMixStreamRow');
    if (streamRow) streamRow.hidden = mix.source !== 'stream';
    syncMixDeviceOptions();
    updateMixStreamStat();
    const pathEl = $('#rackMixFile');
    if (pathEl) {
      const base = mix.path ? String(mix.path).split(/[\\/]/).pop() : 'no file';
      const shown = truncateText(base, 22);
      if (pathEl.textContent !== shown) pathEl.textContent = shown;
      pathEl.title = mix.path || '';
    }
    const off = mix.source === 'none';
    for (const id of ['mix.gain_b', 'mix.xfade', 'mix.law']) {
      const pc = plateControls.get(id);
      if (!pc) continue;
      const title = off ? 'no channel B source' : '';
      if (typeof pc.handle.setDisabled === 'function') pc.handle.setDisabled(off);
      pc.handle.el.title = title;
      if (pc.handle.knobEl) pc.handle.knobEl.title = title;
    }
    if (rackUi.status && typeof rackUi.status.setMuted === 'function') {
      rackUi.status.setMuted(Boolean(mix.mute));
    }
    if (rackUi.muteKey && typeof rackUi.muteKey.setOn === 'function') {
      rackUi.muteKey.setOn(Boolean(mix.mute));
    }
    updateMixReadout();
    syncRenderMixerLine();
    updateRackAudioLine();
    if (state.stage.active) updateStageHud();
  }

  function afterMixChanged() {
    if (!state.booted) return;
    updateFlowStep('mixer');
    scheduleRender(0);
  }

  function setMixSource(source) {
    let next = source === 'file' ? 'file' : (source === 'stream' ? 'stream' : 'none');
    if (next === 'stream' && !mixInputsAvailable()) {
      next = 'none';
      logUi('mix: no audio input device');
    }
    if (state.mix.source === next) {
      syncMixUi();
      return;
    }
    state.mix.source = next;
    syncMixUi();
    afterMixChanged();
    if (next === 'stream') logUi(`mix B input ${state.mix.device || 'default input'}`);
  }

  function setMixDevice(deviceId) {
    const next = deviceId == null ? '' : String(deviceId);
    if ((state.mix.device || '') === next) {
      syncMixUi();
      return;
    }
    state.mix.device = next;
    syncMixUi();
    afterMixChanged();
    logUi(`mix input ${next || 'default input'}`);
  }

  async function pickMixFile() {
    try {
      const path = await invoke('pick_file', { kind: 'music' });
      if (!path) return;
      state.mix.path = path;
      state.mix.source = 'file';
      syncMixUi();
      afterMixChanged();
      logUi(`mix bed ${String(path).split(/[\\/]/).pop()}`);
    } catch (err) {
      showError(errText(err), 'G');
    }
  }

  function clearMixFile() {
    state.mix.path = '';
    state.mix.source = 'none';
    syncMixUi();
    afterMixChanged();
    logUi('mix B off');
  }

  function setSourceMode(mode) {
    const next = mode === 'file' ? 'file' : 'text';
    if (state.sourceMode === next) {
      syncSourceUi();
      return;
    }
    state.sourceMode = next;
    state.lcdTarget = next === 'text' ? { kind: 'text' } : null;
    syncSourceUi();
    if (next === 'text' && rackUi.lcdIdle) updateRackLcdFrame();
    handleSourceEdited();
  }

  // ── plate widget builders ──
  function makePlateKnob(id, opts = {}) {
    const spec = paramSpecs.get(id);
    if (!spec) {
      console.warn(`rack: registry has no ${id}`);
      return null;
    }
    const cont = opts.container;
    if (!cont) return null;
    const value = paramValueOf(spec);
    const handle = window.OWBPlate.knob({
      id,
      label: opts.label != null ? opts.label : (RACK_PLATE_LABELS[id] || spec.label),
      min: spec.min,
      max: spec.max,
      step: spec.step,
      value,
      defaultValue: spec.default,
      size: opts.size || 40,
      format: rackKnobFormat(spec),
      unit: rackKnobUnit(spec),
      onInput: (v) => {
        if (editState.knobDrag.has(id)) editState.knobMoved.add(id);
        state.lcdTarget = { kind: 'param', id, spec };
        showLcdParam(spec, v);
        queueParamWrite(spec, v, { moving: editState.knobDrag.has(id), source: 'knob' });
      },
      onCommit: () => {
        noteParamCommit(id);
      },
      onEdit: (ctx) => {
        state.lcdTarget = { kind: 'param', id, spec };
        // Start the editor from the bare number (discrete: the name), never the unitized
        // plate format (`0°`): the exact-entry parser takes a whole number only.
        const cur = handle.getValue();
        showLcdParam(spec, cur);
        rackUi.lcd.typeValue({
          initial: spec.discrete && spec.discrete.length
            ? String(spec.discrete[discreteIndex(spec, cur)])
            : rackNumberText(spec, cur),
          onCommit: (raw) => commitParamText(spec, raw, handle),
          refocus: handle.knobEl,
        });
      },
      // Right-click: unbound knobs arm MIDI learn (the next CC binds); a bound knob
      // offers unbind. A screen-class id is refused with the status-strip message.
      onContextMenu: (ctx) => handleKnobContextMenu(id, spec, ctx),
    });
    handle.knobEl.addEventListener('pointerdown', () => {
      editState.knobDrag.add(id);
    }, true);
    const end = () => {
      if (editState.knobDrag.has(id)) noteParamCommit(id);
    };
    handle.knobEl.addEventListener('pointerup', end);
    handle.knobEl.addEventListener('pointercancel', end);
    cont.appendChild(handle.el);
    plateControls.set(id, { spec, kind: 'knob', handle });
    const bound = ccBindingForParam(id);
    if (bound) handle.setSubMark(`CC ${bound.cc}`);
    return handle;
  }

  function makePlateSwitch(id, opts = {}) {
    const spec = paramSpecs.get(id);
    if (!spec || !spec.discrete || !spec.discrete.length) {
      console.warn(`rack: registry has no switch ${id}`);
      return null;
    }
    const cont = opts.container;
    if (!cont) return null;
    const options = spec.discrete.map((name, i) => ({ label: rackDiscreteLabel(id, name), value: i }));
    const handle = window.OWBPlate.switch({
      id,
      label: opts.label != null ? opts.label : (RACK_PLATE_LABELS[id] || spec.label),
      options,
      value: discreteIndex(spec, paramValueOf(spec)),
      size: opts.size || 34,
      scale: opts.scale !== false,
      onChange: (v) => {
        const idx = Number(v);
        state.lcdTarget = { kind: 'param', id, spec };
        showLcdParam(spec, idx);
        queueParamWrite(spec, idx, { moving: false, source: 'switch' });
      },
    });
    cont.appendChild(handle.el);
    plateControls.set(id, { spec, kind: 'switch', handle });
    return handle;
  }

  function buildPlateRackControls(byId) {
    if (!window.OWBPlate) {
      console.warn('rack: window.OWBPlate missing — plate widgets not built');
      return;
    }
    plateControls.clear();
    const fill = (sel) => {
      const el = $(sel);
      if (el) el.innerHTML = '';
      return el;
    };

    const heightRow = fill('#rackHeightRow');
    if (heightRow) makePlateKnob('source.height', { container: heightRow, size: 34, label: 'Height' });

    const shape = fill('#rackShapeGrid');
    if (shape) {
      const items = [
        ['fit.margin', 'Fit margin'], ['xform.rz', 'Rotate'], ['xform.sx', 'Scale X'],
        ['xform.sy', 'Scale Y'], ['xform.tx', 'Offset X'], ['xform.ty', 'Offset Y'],
        ['warp.amount', 'Warp'], ['hatch.spacing', 'Hatch'], ['resample.max_step', 'Resample'],
      ];
      for (const [id, label] of items) makePlateKnob(id, { container: shape, size: 40, label });
    }

    const body3d = fill('#rack3dBody');
    if (body3d) {
      const items = [
        ['knob', 'xform.rx'], ['knob', 'xform.ry'], ['knob', 'xform.tz'], ['knob', 'xform.sz'],
        ['knob', 'xform.sh_xy'], ['knob', 'xform.sh_xz'], ['knob', 'xform.sh_yz'], ['switch', 'warp.kind'],
        ['switch', 'warp.axis'], ['knob', 'hatch.angle_deg'], ['knob', 'select.group'], ['switch', 'cam.mode'],
        ['knob', 'cam.yaw'], ['knob', 'cam.pitch'], ['knob', 'cam.dist'], ['knob', 'cam.fov'], ['knob', 'cam.ortho_h'],
      ];
      for (const [kind, id] of items) {
        if (kind === 'switch') makePlateSwitch(id, { container: body3d, size: 34, scale: true });
        else makePlateKnob(id, { container: body3d, size: 34 });
      }
    }

    const preset = fill('#rackMotionPreset');
    if (preset) makePlateSwitch('motion.preset', { container: preset, size: 34, scale: false, label: 'Preset' });
    const mgrid = fill('#rackMotionGrid');
    if (mgrid) {
      makePlateKnob('motion.amp', { container: mgrid, size: 40, label: 'Amount' });
      makePlateKnob('motion.period_beats', { container: mgrid, size: 40, label: 'Period' });
      makePlateKnob('motion.loop', { container: mgrid, size: 40, label: 'Loop' });
    }
    const mphase = fill('#rackMotionPhase');
    if (mphase) makePlateKnob('motion.phase', { container: mphase, size: 34, label: '' });

    const scanOrder = fill('#rackScanOrder');
    if (scanOrder) makePlateSwitch('scan.order', { container: scanOrder, size: 34, label: 'Order' });
    const scanBudget = fill('#rackScanBudget');
    if (scanBudget) makePlateSwitch('scan.budget', { container: scanBudget, size: 34, label: 'Budget' });
    const scanSamples = fill('#rackScanSamples');
    if (scanSamples) makePlateKnob('scan.samples', { container: scanSamples, size: 52, label: 'Samples' });
    const scanBlank = fill('#rackScanBlank');
    if (scanBlank) makePlateKnob('scan.blank_samples', { container: scanBlank, size: 52, label: 'Blank smp' });

    const lookGrid = fill('#rackLookGrid');
    if (lookGrid) {
      const items = [
        ['look.exposure', 'Exposure'], ['look.bloom', 'Bloom'],
        ['look.halo', 'Halation'], ['look.persistence', 'Persistence'],
      ];
      for (const [id, label] of items) makePlateKnob(id, { container: lookGrid, size: 46, label });
    }

    const mixGrid = fill('#rackMixGrid');
    if (mixGrid) {
      makePlateKnob('mix.gain_a', { container: mixGrid, size: 40, label: 'A gain' });
      makePlateKnob('mix.gain_b', { container: mixGrid, size: 40, label: 'B gain' });
      makePlateKnob('mix.xfade', { container: mixGrid, size: 40, label: 'Crossfade' });
      makePlateSwitch('mix.law', { container: mixGrid, size: 40, label: 'Law', scale: false });
    }
    syncMixUi();
    syncMotionRows();
  }

  // ── Rack shell: nameplate, keys, LCD, CRT, status strip, source rocker ──
  function buildRackShell() {
    const P = window.OWBPlate;
    if (!P) {
      console.warn('rack: window.OWBPlate missing — shell not built');
      return;
    }
    // LCD (editable:false; we open the editor ourselves so idle clicks edit the source).
    if ($('#rackLcdSlot')) {
      const lcd = P.lcd({
        key: 'FRAME',
        value: '000 / 119',
        right: '512² · IDEAL-DC',
        editable: false,
      });
      lcd.el.id = 'rackLcd';
      lcd.el.classList.add('pl-lcd--440');
      lcd.el.setAttribute('tabindex', '0');
      lcd.el.setAttribute('role', 'button');
      lcd.el.setAttribute('aria-label', 'Control LCD — click to type a value');
      $('#rackLcdSlot').appendChild(lcd.el);
      lcd.el.addEventListener('click', () => {
        if (!lcd.isEditing()) openLcdEditor();
      });
      lcd.el.addEventListener('keydown', (e) => {
        if (e.key === 'Enter' || e.key === ' ') {
          if (lcd.isEditing()) return;
          e.preventDefault();
          // Space/Enter on the LCD opens the editor only: do not also hit the global
          // transport shortcut (B16).
          e.stopPropagation();
          openLcdEditor();
        }
      });
      rackUi.lcd = lcd;
    }

    // Nameplate head right: rocker + OPEN / SAVE / RENDER / STAGE / RESET.
    const headR = $('#rackHeadR');
    if (headR) {
      const rocker = P.rocker({
        id: 'surface',
        label: 'Surface',
        options: ['RACK', 'SEQ'],
        value: 'RACK',
        onChange: (v) => switchSurface(v === 'SEQ' ? 'show' : 'rack'),
      });
      rocker.el.id = 'rackRocker';
      headR.appendChild(rocker.el);
      rackUi.rocker = rocker;
      const addKey = (id, label, onClick, extraClass) => {
        const k = P.keycap({ id, label, onClick, className: extraClass || '' });
        headR.appendChild(k.el);
        return k;
      };
      addKey('open', 'OPEN', () => openProject());
      addKey('save', 'SAVE', () => saveProject());
      rackUi.renderKey = addKey('render', 'RENDER', () => openRender());
      addKey('stage', 'STAGE', () => enterStage('rack'));
      const resetKey = P.keycap({ id: 'reset', label: 'RESET', onClick: () => resetRackParams() });
      resetKey.el.id = 'rackReset';
      resetKey.el.title = 'Reset all parameters to their defaults';
      headR.appendChild(resetKey.el);
      rackUi.resetKey = resetKey;
      // Developer drawer toggle on the plate (`D` is the primary path; the plate key
      // mirrors it).
      const devKey = P.keycap({ id: 'dev', label: 'DEV', onClick: () => setDevDrawer(!drawerOpen) });
      devKey.el.id = 'rackDevToggle';
      devKey.el.title = 'Developer drawer (D)';
      devKey.el.setAttribute('aria-controls', 'devDrawer');
      devKey.el.setAttribute('aria-expanded', 'false');
      headR.appendChild(devKey.el);
      rackUi.devToggle = devKey.el;
    }

    // Source rocker in panel A.
    if ($('#rackSourceRocker')) {
      const sr = P.rocker({
        id: 'source.mode',
        label: 'Source type',
        options: ['TEXT', 'FILE'],
        value: state.sourceMode === 'file' ? 'FILE' : 'TEXT',
        onChange: (v) => setSourceMode(v === 'FILE' ? 'file' : 'text'),
      });
      sr.el.id = 'rackSourceRockerUi';
      $('#rackSourceRocker').appendChild(sr.el);
      rackUi.sourceRocker = sr;
    }

    // Channel B source rocker in the G Mixer panel (OFF | FILE, plus STREAM when the
    // host reports a capture device — see buildMixSourceRocker).
    buildMixSourceRocker();

    // CRT: 512² glass with the preview canvas as its content child.
    if ($('#rackCrtSlot')) {
      const empty = document.createElement('div');
      empty.className = 'rk-tube-empty';
      empty.id = 'scopeEmpty';
      empty.textContent = 'NO SOURCE';
      const canvas = document.createElement('canvas');
      canvas.id = 'scopeCanvas';
      canvas.width = 512;
      canvas.height = 512;
      canvas.setAttribute('aria-hidden', 'true');
      const crt = P.crt({
        size: 512,
        children: [empty, canvas],
        chinLeft: 'RACK · P31 · FRAME 000 / 119',
        chinRight: '512² · IDEAL-DC · 60.00 HZ SCOPE',
      });
      crt.glass.id = 'scopeScreen';
      $('#rackCrtSlot').appendChild(crt.el);
      rackUi.crt = crt;
    }

    // Loop / Mute keys on the transport row.
    if ($('#rackLoopKey')) {
      const loopKey = P.keycap({
        id: 'loop',
        label: 'LOOP',
        sub: 'L',
        on: state.loop,
        onClick: () => toggleLoop(),
      });
      loopKey.el.id = 'rackLoopKeyBtn';
      $('#rackLoopKey').appendChild(loopKey.el);
      rackUi.loopKey = loopKey;
    }
    if ($('#rackMuteKey')) {
      const muteKey = P.keycap({
        id: 'mute',
        label: 'MUTE',
        sub: 'M',
        on: Boolean(state.mix.mute),
        onClick: () => toggleMute(),
      });
      muteKey.el.id = 'rackMuteKeyBtn';
      muteKey.el.title = 'Mute the Rack output (M)';
      $('#rackMuteKey').appendChild(muteKey.el);
      rackUi.muteKey = muteKey;
    }

    // Look defaults key in the slate E panel.
    if ($('#rackLookDefaults')) {
      const k = P.keycap({ id: 'lookDefaults', label: 'LOOK DEFAULTS', onClick: () => resetLookDefaults() });
      $('#rackLookDefaults').appendChild(k.el);
    }

    // Status strip + MOD · SEEK tag.
    if ($('#rackStatusSlot')) {
      const st = P.statusStrip({
        led: true,
        message: ['READY', 'LOOP ON', `${state.motion.loop || 120} FR`].join(' · '),
        legend: true,
        file: sourceLabel(),
        tempo: `120.0 BPM · 4/4 · ${sampleBudget()} SMP/FRAME @ 96 KHZ`,
      });
      st.el.id = 'rackStatus';
      $('#rackStatusSlot').appendChild(st.el);
      rackUi.status = st;
      const tag = document.createElement('span');
      tag.className = 'rk-seek';
      tag.id = 'rackSeekTag';
      tag.textContent = 'MOD · SEEK';
      tag.hidden = true;
      const fileEl = st.el.querySelector('.pl-file');
      if (fileEl && fileEl.parentNode === st.el) st.el.insertBefore(tag, fileEl);
      else st.el.appendChild(tag);
      rackUi.seekTag = tag;
    }

    // Glyph slot: click / Enter edits the text source in the LCD.
    const glyph = $('#rackGlyphSlot');
    if (glyph) {
      glyph.addEventListener('click', () => openSourceTextEditor());
      glyph.addEventListener('keydown', (e) => {
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault();
          e.stopPropagation();
          openSourceTextEditor();
        }
      });
    }
  }

  function buildRackControls(registry) {
    paramSpecs.clear();
    paramControls.clear();
    plateControls.clear();
    for (const spec of registry) paramSpecs.set(spec.id, spec);
    const byId = paramSpecs;
    // The Settings dialog still owns the four screen-class look sliders and the
    // scan.blanking row until h6 rebuilds the sheets; the Rack plate mirrors them.
    const screenRoot = $('#rackScreenGroups');
    if (screenRoot) {
      screenRoot.innerHTML = '';
      for (const group of SCREEN_LAYOUT) screenRoot.appendChild(buildRackGroup(group, byId));
    }
    const advScreen = $('#rackAdvancedScreen');
    if (advScreen) {
      advScreen.innerHTML = '';
      for (const id of RACK_ADVANCED_SCREEN_IDS) {
        const spec = byId.get(id);
        if (!spec) {
          console.warn(`rack: registry has no ${id}`);
          continue;
        }
        advScreen.appendChild(buildParamRow(spec));
      }
    }
    buildPlateRackControls(byId);
  }

  /// One registry-driven group (its head + one row per id, in order), the section
  /// element `buildRackControls` places in the Rack column or the Settings dialog.
  function buildRackGroup(group, byId) {
    const section = document.createElement('section');
    section.className = 'rack-group';
    section.dataset.rackGroup = group.title.toLowerCase();
    const head = document.createElement('div');
    head.className = 'group-head';
    const name = document.createElement('span');
    name.className = 'group-name';
    name.textContent = group.title;
    head.appendChild(name);
    section.appendChild(head);
    for (const id of group.ids) {
      const spec = byId.get(id);
      if (!spec) {
        console.warn(`rack: registry has no ${id}`);
        continue;
      }
      section.appendChild(buildParamRow(spec));
    }
    if (group.disclosure === '3d') section.appendChild(build3dDisclosure(byId));
    return section;
  }

  // ── SEQ deck widgets (plate) ──────────────────────────────────────────
  // The shell (LCD, nameplate keys, CRT, cue switches/knobs, status strip) is built
  // once at init; the registry-bound scene/look knobs are built when `param_registry`
  // arrives. Every writer below is safe to call before the widgets exist.
  function seqEl(tag, cls, text) {
    const el = document.createElement(tag);
    if (cls) el.className = cls;
    if (text !== undefined && text !== null) el.textContent = String(text);
    return el;
  }

  function seqPad2(n) {
    const v = Math.max(0, Math.round(Number(n) || 0));
    return String(v).padStart(2, '0');
  }

  function buildSeqShell() {
    const P = window.OWBPlate;
    if (!P || !$('#seqSurface')) return;

    const lcdSlot = $('#seqLcdSlot');
    if (lcdSlot) {
      const lcd = P.lcd({
        key: 'BEAT 0.00',
        value: '/ 0.0',
        right: 'NO PROJECT',
        editable: false,
      });
      lcd.el.id = 'seqLcd';
      lcd.el.classList.add('pl-lcd--440');
      lcdSlot.appendChild(lcd.el);
      const valWrap = lcd.el.querySelector('.pl-lv');
      if (valWrap) valWrap.appendChild(seqEl('i', 'sd-cur'));
      seqUi.lcd = lcd;
    }

    const headR = $('#seqHeadR');
    if (headR) {
      const rocker = P.rocker({
        id: 'surface',
        label: 'Surface',
        options: ['RACK', 'SEQ'],
        value: 'SEQ',
        onChange: (v) => switchSurface(v === 'RACK' ? 'rack' : 'show'),
      });
      rocker.el.id = 'seqRocker';
      headR.appendChild(rocker.el);
      seqUi.rocker = rocker;
      const addKey = (id, label, onClick) => {
        const k = P.keycap({ id, label, onClick });
        headR.appendChild(k.el);
        return k;
      };
      addKey('open', 'OPEN', () => openProject());
      addKey('save', 'SAVE', () => saveProject());
      seqUi.renderKey = addKey('render', 'RENDER', () => openRender());
      const stageKey = P.keycap({ id: 'stage', label: 'STAGE', onClick: () => enterStage('show') });
      stageKey.el.id = 'wbStage';
      headR.appendChild(stageKey.el);
      // Slot parity with the Rack head (B07): [rocker, OPEN, SAVE, RENDER, STAGE, RESET,
      // DEV]. RESET only means something on the Rack, so SEQ carries an invisible RESET
      // slot: same key cluster width, so the LCD slot and the RACK|SEQ rocker sit at the
      // same x on both surfaces instead of sliding by one keycap.
      const resetSlot = P.keycap({ id: 'reset-slot', label: 'RESET', onClick: () => {} });
      resetSlot.el.id = 'seqResetSlot';
      resetSlot.el.style.visibility = 'hidden';
      resetSlot.el.style.pointerEvents = 'none';
      resetSlot.el.tabIndex = -1;
      resetSlot.el.setAttribute('aria-hidden', 'true');
      headR.appendChild(resetSlot.el);
      const devKey = P.keycap({ id: 'dev', label: 'DEV', onClick: () => setDevDrawer(!drawerOpen) });
      devKey.el.id = 'seqDevToggle';
      devKey.el.title = 'Developer drawer (D)';
      devKey.el.setAttribute('aria-controls', 'devDrawer');
      devKey.el.setAttribute('aria-expanded', 'false');
      headR.appendChild(devKey.el);
      seqUi.devToggle = devKey.el;
    }

    const crtSlot = $('#seqCrtSlot');
    if (crtSlot) {
      const empty = seqEl('div', 'screen-empty');
      empty.id = 'wbEmpty';
      empty.append(seqEl('div', 'boot-ring'), seqEl('span', null, 'NO PROJECT'));
      const canvas = document.createElement('canvas');
      canvas.id = 'wbCanvas';
      canvas.width = 256;
      canvas.height = 256;
      canvas.setAttribute('aria-hidden', 'true');
      const crt = P.crt({
        size: 264,
        children: [empty, canvas],
        chinLeft: 'SCENE — · BEAT 0.00',
        chinRight: '512² · IDEAL-DC · 60.00 HZ SCOPE',
      });
      crt.glass.id = 'wbScreen';
      crtSlot.appendChild(crt.el);
      // Rebuild the two chin lines with the SEQ OSD ids (cue, beat, res, profile, Hz).
      crt.chin.innerHTML = '';
      const line1 = seqEl('span');
      const cueEl = seqEl('b', null, 'SCENE —');
      cueEl.id = 'wbOsdCue';
      const beatEl = seqEl('span', null, 'BEAT 0.00');
      beatEl.id = 'wbOsdBeat';
      line1.append(cueEl, document.createTextNode(' · '), beatEl);
      const line2 = seqEl('span');
      const resEl = seqEl('span', null, '512²');
      resEl.id = 'wbOsdRes';
      const profEl = seqEl('span', null, 'IDEAL-DC');
      profEl.id = 'wbOsdProfile';
      const hzEl = seqEl('span', null, '60.00');
      hzEl.id = 'seqScopeHz';
      line2.append(
        resEl, document.createTextNode(' · '), profEl,
        document.createTextNode(' · '), hzEl, document.createTextNode(' HZ SCOPE')
      );
      crt.chin.append(line1, line2);
      seqUi.crt = crt;
    }

    const kindSlot = $('#seqCueKindSlot');
    if (kindSlot) {
      const sw = P.switch({
        id: 'seq.cue.kind',
        label: 'Kind',
        options: SEQ_KINDS.map((k) => k.toUpperCase()),
        value: 'CUT',
        size: 34,
        onChange: (value, idx) => onSeqCueTransitionInput('kind', idx),
      });
      kindSlot.appendChild(sw.el);
      seqUi.kindSw = sw;
    }
    const easeSlot = $('#seqCueEaseSlot');
    if (easeSlot) {
      const sw = P.switch({
        id: 'seq.cue.ease',
        label: 'Ease',
        options: ['LIN', 'IN', 'OUT', 'IN_OUT'],
        value: 'LIN',
        size: 34,
        onChange: (value, idx) => onSeqCueTransitionInput('ease', idx),
      });
      easeSlot.appendChild(sw.el);
      seqUi.easeSw = sw;
    }
    const beatsSlot = $('#seqCueBeatsSlot');
    if (beatsSlot) {
      const k = P.knob({
        id: 'seq.cue.beats',
        label: 'Beats',
        min: 0,
        max: 64,
        step: 0.25,
        value: 0,
        size: 40,
        format: (v) => Number(v).toFixed(1),
        lcd: seqUi.lcd,
        // SEQ deck knobs have no document default to reset to (right-click is a no-op).
        onContextMenu: () => {},
        onInput: (v) => onSeqCueTransitionInput('beats', v),
      });
      beatsSlot.appendChild(k.el);
      seqUi.beatsKnob = k;
    }
    const lenSlot = $('#seqCueLenSlot');
    if (lenSlot) {
      const k = P.knob({
        id: 'seq.cue.len',
        label: 'Len',
        min: 0.25,
        max: 1024,
        step: 0.25,
        value: 8,
        size: 40,
        format: (v) => Number(v).toFixed(1),
        unit: 'b',
        lcd: seqUi.lcd,
        onContextMenu: () => {},
        onInput: (v) => onSeqCueLenInput(v),
      });
      lenSlot.appendChild(k.el);
      seqUi.lenKnob = k;
    }
    const bpmSlot = $('#seqBpmSlot');
    if (bpmSlot) {
      const k = P.knob({
        id: 'seq.bpm',
        label: '',
        min: 20,
        max: 300,
        step: 0.5,
        value: 120,
        size: 34,
        format: (v) => Number(v).toFixed(1),
        lcd: seqUi.lcd,
        onContextMenu: () => {},
        onInput: (v) => onSeqBpmInput(v),
      });
      k.el.id = 'wbBpm';
      bpmSlot.appendChild(k.el);
      seqUi.bpmKnob = k;
    }
    const loopSlot = $('#seqLoopSlot');
    if (loopSlot) {
      const k = P.keycap({
        id: 'loop',
        label: 'LOOP',
        sub: 'L',
        on: false,
        onClick: () => toggleWbLoop(),
      });
      k.el.id = 'wbLoop';
      loopSlot.appendChild(k.el);
      seqUi.loopKey = k;
    }
    const quantSlot = $('#seqQuantSlot');
    if (quantSlot) {
      const k = P.keycap({
        id: 'seq.quantise',
        label: 'Q BEAT',
        sub: 'Q',
        onClick: () => cycleWbQuantise(),
      });
      k.el.id = 'seqQuantKey';
      quantSlot.appendChild(k.el);
      seqUi.quantKey = k;
    }

    const statusSlot = $('#seqStatusSlot');
    if (statusSlot) {
      const st = P.statusStrip({
        led: true,
        message: 'READY · NO PROJECT',
        legend: true,
        file: 'no project',
        tempo: '',
      });
      st.el.id = 'seqStatus';
      st.el.classList.add('sd-status');
      statusSlot.appendChild(st.el);
      seqUi.status = st;
    }
    seqUi.built = true;
  }

  function seqKnobFormat(id, spec) {
    if (id === 'motion.period_beats') return (v) => Number(v).toFixed(1);
    return rackKnobFormat(spec);
  }

  function seqKnobUnit(id) {
    return id === 'motion.period_beats' ? 'b' : '';
  }

  // Scene Signal: FIT / WARP / MOTION / PERIOD. A drag sets the selected cue's scene
  // parameters (creating the scene on first use, see `onSeqSceneParamInput`).
  function buildSeqControls() {
    if (!seqUi.built) return;
    const P = window.OWBPlate;
    const sigRoot = $('#seqSignalGrid');
    if (sigRoot) {
      sigRoot.innerHTML = '';
      seqUi.sceneKnobs = {};
      const entries = [
        ['fit.margin', 'Fit'],
        ['warp.amount', 'Warp'],
        ['motion.amp', 'Motion'],
        ['motion.period_beats', 'Period'],
      ];
      for (const [id, label] of entries) {
        const spec = paramSpecs.get(id);
        if (!spec) continue;
        const knob = P.knob({
          id,
          label,
          min: spec.min,
          max: spec.max,
          step: spec.step,
          value: spec.default,
          size: 46,
          format: seqKnobFormat(id, spec),
          unit: seqKnobUnit(id),
          lcd: seqUi.lcd,
          onInput: (v) => onSeqSceneParamInput(id, v),
        });
        sigRoot.appendChild(knob.el);
        seqUi.sceneKnobs[id] = { spec, knob };
      }
    }
    const lookRoot = $('#seqLookGrid');
    if (lookRoot) {
      lookRoot.innerHTML = '';
      seqUi.lookKnobs = {};
      const entries = [
        ['look.exposure', 'Exposure'],
        ['look.bloom', 'Bloom'],
        ['look.halo', 'Halation'],
        ['look.persistence', 'Persistence'],
      ];
      for (const [id, label] of entries) {
        const spec = paramSpecs.get(id);
        if (!spec) continue;
        const knob = P.knob({
          id,
          label,
          min: spec.min,
          max: spec.max,
          step: spec.step,
          value: spec.default,
          size: 34,
          format: seqKnobFormat(id, spec),
          lcd: seqUi.lcd,
          onInput: (v) => onSeqLookInput(id, v),
        });
        lookRoot.appendChild(knob.el);
        seqUi.lookKnobs[id] = { spec, knob };
      }
    }
    if (wbp().doc) {
      wbp().sceneUiCue = -1;
      wbp().metaCue = -1;
    }
    updateSeqDoc();
  }

  // One `set_param` round trip per edit, and one in flight per parameter: a slider drag
  // emits an `input` event per animation frame, so only the oldest in-flight write is
  // awaited and the newest value waits behind it (intermediate values are dropped).
  function bindParamControl(spec, el) {
    let inflight = false;
    let latest = null;
    const pump = async () => {
      if (inflight) return;
      inflight = true;
      while (latest !== null) {
        const raw = latest;
        latest = null;
        await writeParam(spec, raw);
      }
      inflight = false;
    };
    el.addEventListener(spec.discrete ? 'change' : 'input', () => {
      latest = Number(el.value);
      pump();
    });
  }

  // One `set_param` round trip per edit. The UI follows the clamped result; edits that
  // arrive while an older write is in flight are dropped when the older reply lands.
  // `opts.moving` is true while a plate knob is dragged (fastSeek path); `opts.source`
  // names the producer (`knob`, `switch`, `lcd`, `cc`). Look/tube edits never fast-seek.
  async function writeParam(spec, raw, opts = {}) {
    if (!Number.isFinite(raw)) return null;
    const seq = (paramSeq.get(spec.id) || 0) + 1;
    paramSeq.set(spec.id, seq);
    try {
      const clamped = await invoke('set_param', { id: spec.id, value: raw });
      if (paramSeq.get(spec.id) !== seq) return null;
      state.paramValues[spec.id] = clamped;
      // A manual edit takes the knob back from a live CC echo (the next CC message
      // echoes again); an unbind has already cleared it.
      delete ccUi.echo[spec.id];
      setParamUiValue(spec, clamped);
      applyParamToRenderState(spec.id, clamped);
      // CC edits are moving edits too: fastSeek while the CC stream is live.
      const movingEdit = Boolean(opts.moving || opts.source === 'cc');
      noteParamEdit(spec.id, { moving: movingEdit });
      // Any parameter the oscillation carries marks the SEQ↔Rack binding dirty (profile,
      // look, motion, mix, the graph ids); `render.*` is not part of an oscillation.
      if (state.rackOsc && !String(spec.id).startsWith('render.')) state.rackOsc.dirty = true;
      if (spec.id === 'render.preview_fps') {
        // Playback rate only: reschedule the running transports, no frame render.
        rescheduleTransports();
        return clamped;
      }
      if (spec.id === 'look.kind' || spec.id === 'profile.kind' || spec.id === 'render.raster') {
        // Static Rack controls over registry params: a tube/re-plan edit on the visible
        // surface. Saving Settings on SEQ/Stage must not schedule a hidden Rack render
        // that overwrites the Rack status strip (J15).
        if (rackSurfaceVisible()) {
          scheduleRender(20);
        } else {
          refreshShowPreview(spec.id === 'render.raster');
        }
        return clamped;
      }
      if (TUBE_LOOK_IDS.has(spec.id)) {
        if (rackSurfaceVisible()) {
          // Coalesce only while the knob is still under the pointer: a committed edit
          // (pointer up, LCD entry, keyboard step) asks for the exact frame at once
          // (issue #8). The check is live — `opts.moving` is captured when the write is
          // queued and the pointer is usually up by the time set_param replies.
          const dragging = opts.source === 'knob' && editState.knobDrag.has(spec.id);
          scheduleRender(dragging ? 30 : 0);
        }
        return clamped;
      }
      // Everything else reaches the renderer through the backend-built Rack graph.
      markRackChange({ id: spec.id, policyOnly: true, delay: 0 });
      return clamped;
    } catch (err) {
      const msg = (err && err.message) || String(err);
      const prev = Number.isFinite(Number(state.paramValues[spec.id]))
        ? Number(state.paramValues[spec.id])
        : spec.default;
      setParamUiValue(spec, prev);
      if (state.lcdTarget && state.lcdTarget.kind === 'param' && state.lcdTarget.id === spec.id) {
        showLcdParam(spec, prev);
      }
      logUi(`set_param ${spec.id}: ${msg}`);
      showError(`set_param ${spec.id}: ${msg}`, spec.id);
      console.warn(`set_param ${spec.id}`, err);
      return null;
    }
  }

  const TUBE_LOOK_IDS = new Set(['look.exposure', 'look.bloom', 'look.halo', 'look.persistence']);

  // The Rack is the visible render surface unless Show or a Show-Stage is up.
  function rackSurfaceVisible() {
    if (state.workbench) return false;
    if (state.stage.active && state.stage.prev === 'show') return false;
    return true;
  }

  // Re-render the visible SEQ/Stage frame after a registry change (e.g. raster).
  function refreshShowPreview(reset) {
    if (!wbp().doc) return;
    if (state.workbench || (state.stage.active && state.stage.prev === 'show')) {
      renderProjectFrame(reset);
    }
  }

  function rescheduleTransports() {
    // Preview cadence lives in the Rust preview thread: one snapshot update picks up
    // the new fps (on demand while paused, at the next tick while playing).
    if (state.booted && rackSurfaceVisible()) scheduleRender(0);
    if (wbp().playing) renderProjectFrame(false);
  }

  // Mirror the registry values the render request still carries as top-level fields
  // (the tube sliders and the loop length) into `state`. Every other id reaches the
  // renderer through the backend-built Rack graph.
  function applyParamToRenderState(id, value) {
    if (TUBE_LOOK_IDS.has(id)) {
      if (!state.tube) state.tube = {};
      state.tube[id.slice('look.'.length)] = value;
      return;
    }
    if (id === 'motion.loop') {
      state.motion.loop = Math.max(1, Math.round(value));
      if (state.frame >= state.motion.loop) state.frame = 0;
      updateTransport();
      updateRackFacts();
    }
  }

  function seedRenderState(values) {
    const v = (id) => {
      const raw = values ? values[id] : undefined;
      if (Number.isFinite(raw)) return raw;
      const spec = paramSpecs.get(id);
      return spec ? spec.default : 0;
    };
    state.tube = {
      exposure: v('look.exposure'),
      bloom: v('look.bloom'),
      halo: v('look.halo'),
      persistence: v('look.persistence'),
    };
    state.motion.loop = Math.max(1, Math.round(v('motion.loop')));
    if (state.frame >= state.motion.loop) state.frame = 0;
    updateTransport();
    updateRackFacts();
  }

  async function initParamRack() {
    const registry = await invoke('param_registry');
    const values = await invoke('get_params');
    state.registryCounts = {
      signal: registry.filter((s) => s.class === 'signal').length,
      screen: registry.filter((s) => s.class === 'screen').length,
    };
    // Every registry id is present in the store map; fill any gap from the spec default.
    state.paramValues = { ...(values || {}) };
    for (const spec of registry) {
      if (!Number.isFinite(Number(state.paramValues[spec.id]))) {
        state.paramValues[spec.id] = spec.default;
      }
    }
    state.rackDirty = true;
    buildRackControls(registry);
    configureStaticParamControls();
    buildSeqControls();
    applyParamValues(state.paramValues);
    seedRenderState(state.paramValues);
    syncMotionRows();
    syncSourceUi();
    syncMixUi();
    updateRackEmptyState();
    updateRackLcdFrame();
    refreshRackStatus();
  }

  // C7: a loaded/applied custom graph seeds the backend parameter store (the render
  // request's `seedParams: true`). Re-read `get_params` afterwards so the Rack rows and
  // `state.paramValues` carry the seeded transform instead of overwriting it on the next
  // Rack edit.
  async function refreshParamValuesFromBackend() {
    try {
      const values = await invoke('get_params');
      if (!values) return;
      const next = { ...state.paramValues };
      for (const [id, v] of Object.entries(values)) {
        if (Number.isFinite(Number(v))) next[id] = Number(v);
      }
      for (const spec of paramSpecs.values()) {
        if (!Number.isFinite(Number(next[spec.id]))) next[spec.id] = spec.default;
      }
      state.paramValues = next;
      applyParamValues(state.paramValues);
      seedRenderState(state.paramValues);
    } catch (err) {
      console.warn('get_params', err);
    }
  }

  // Wait for the Rack render pipeline to go idle (a call made while a request is in
  // flight only queues one more render and returns before the backend has run), then
  // for the frame itself: it arrives later over the preview channel.
  async function waitForRackIdle() {
    const startFrames = pv.framesRx;
    const deadline = performance.now() + 3000;
    while (state.busy || (pv.framesRx === startFrames && !state.lastError && performance.now() < deadline)) {
      await new Promise((resolve) => setTimeout(resolve, 15));
    }
  }

  // Stage canvas is painted by the preview worker (or the main-thread fallback);
  // this clears it on Stage enter/exit.
  function clearStageCanvas() {
    if (pv.worker) {
      pv.worker.postMessage({ type: 'clear', key: 'stage' });
      return;
    }
    const canvas = $('#stageCanvas');
    const ctx = canvas && canvas.getContext('2d');
    if (ctx) ctx.clearRect(0, 0, canvas.width, canvas.height);
  }

  async function renderRackToStore() {
    await renderNow();
    await waitForRackIdle();
  }

  // Oracle is a grayscale raster; the OSD carries the look, so nothing to update here.

  // ───────────────────────────── app settings ─────────────────────────────
  function setSelectValue(sel, value) {
    if (!sel) return false;
    const want = value == null ? '' : String(value);
    for (const opt of sel.options) {
      if (opt.value === want) {
        sel.value = want;
        return true;
      }
    }
    return false;
  }

  // The Settings dialog's raster / fps controls are the registry params
  // `render.raster` / `render.preview_fps`, so they read the derived preview state and
  // have the same option list/bounds as the Rack controls (C4/C5/J7).
  function syncSettingsControls() {
    const res = $('#settingsPreviewRes');
    if (res) setSelectValue(res, state.preview.res);
    const fps = $('#settingsPreviewFps');
    if (fps) fps.value = String(Math.round(state.preview.playFps));
    setText('#settingsPreviewFpsValue', String(Math.round(state.preview.playFps)));
    const tail = $('#settingsReplayTail');
    if (tail) tail.value = String(replayTailFrames());
    const settle = $('#settingsReplaySettle');
    if (settle) settle.value = String(replaySettleMs());
    setText('#settingsReplaySettleValue', String(replaySettleMs()));
  }

  // ── Stage video output (issue #28) ────────────────────────────────────────────
  // The preview thread forwards the Stage frame to an NDI sender when the app is built
  // with the `ndi` feature and the OUTPUT toggle is on (`videoOut` / `videoOutName` in
  // settings.json). The name sanitizer mirrors the backend's: control characters
  // dropped, trimmed, empty → `OWB Stage`, at most 64 characters. `video_out_status`
  // feeds the note under the controls.
  const VIDEO_OUT_DEFAULT_NAME = 'OWB Stage';

  function normalizeVideoOutName(name) {
    const cleaned = String(name == null ? '' : name).replace(/[\u0000-\u001f\u007f]/g, '').trim();
    const cut = Array.from(cleaned).slice(0, 64).join('').trimEnd();
    return cut || VIDEO_OUT_DEFAULT_NAME;
  }

  function syncVideoOutSettingsUi() {
    const chk = $('#settingsVideoOut');
    if (chk) chk.checked = Boolean(appSettings.videoOut);
    const nameIn = $('#settingsVideoOutName');
    if (nameIn) {
      nameIn.value = normalizeVideoOutName(appSettings.videoOutName);
      nameIn.disabled = !chk || !chk.checked;
    }
  }

  function initVideoOutSettingsUi() {
    const chk = $('#settingsVideoOut');
    if (!chk || chk.dataset.bound) return;
    chk.dataset.bound = '1';
    chk.addEventListener('change', () => {
      const nameIn = $('#settingsVideoOutName');
      if (nameIn) nameIn.disabled = !chk.checked;
    });
  }

  async function refreshVideoOutStatus() {
    const note = $('#settingsVideoOutNote');
    if (!note) return;
    let st = null;
    try {
      st = await invoke('video_out_status');
    } catch (err) {
      st = null;
    }
    if (!st || typeof st !== 'object') {
      setText('#settingsVideoOutNote', 'NDI output status unavailable in this build');
      return;
    }
    if (!st.compiled) {
      setText('#settingsVideoOutNote',
        'This build has no NDI output — build the app with --features ndi and install the NDI 6 runtime');
      return;
    }
    if (st.error) {
      setText('#settingsVideoOutNote', `NDI error — ${st.error}`);
      return;
    }
    if (!st.enabled) {
      setText('#settingsVideoOutNote', 'NDI output off');
      return;
    }
    const frames = Number(st.framesSent) || 0;
    if (st.active) {
      setText('#settingsVideoOutNote',
        `NDI live — "${st.name}" · ${frames} frame${frames === 1 ? '' : 's'} sent`);
      return;
    }
    setText('#settingsVideoOutNote', `NDI armed — "${st.name}" · enter Stage to send frames`);
  }

  // Apply persisted settings: the audio device lands in `appSettings`; the raster and
  // fps are the registry params (`render.raster`, `render.preview_fps`) — persisted
  // values are normalized to what the registry exposes (an old 1024 maps to the
  // nearest available raster, fps clamps to the spec range) and written through
  // `set_param`, never as a side channel.
  async function applyAppSettings(settings, rerender = true) {
    const s = settings || {};
    const rasterIdx = rasterIndexFor(s.previewRes);
    const names = rasterNames();
    const rasterRes = names[Math.max(0, Math.min(names.length - 1, rasterIdx))] || DEFAULT_SETTINGS.previewRes;
    const fps = clampPreviewFps(s.previewFps);
    if (Number(s.previewRes) !== rasterRes) {
      console.warn(`settings: previewRes ${s.previewRes} is not a registry raster — using ${rasterRes}`);
    }
    appSettings = {
      audioOutputDevice: s.audioOutputDevice ? String(s.audioOutputDevice) : null,
      midiInEnabled: Boolean(s.midiInEnabled),
      midiInPort: s.midiInPort ? String(s.midiInPort) : null,
      previewRes: rasterRes,
      previewFps: fps,
      replayTailFrames: Number.isFinite(Number(s.replayTailFrames))
        ? Math.max(0, Math.min(600, Math.round(Number(s.replayTailFrames))))
        : DEFAULT_SETTINGS.replayTailFrames,
      replaySettleMs: Number.isFinite(Number(s.replaySettleMs))
        ? Math.max(0, Math.min(5000, Math.round(Number(s.replaySettleMs))))
        : DEFAULT_SETTINGS.replaySettleMs,
      videoOut: Boolean(s.videoOut),
      videoOutName: normalizeVideoOutName(s.videoOutName),
    };
    syncMidiSettingsUi();
    syncVideoOutSettingsUi();
    if (appSettings.audioOutputDevice === null ||
        !setSelectValue($('#wbDevice'), appSettings.audioOutputDevice)) {
      setSelectValue($('#wbDevice'), null);
    }
    const resSpec = paramSpecs.get('render.raster');
    if (resSpec && discreteIndex(resSpec, state.paramValues['render.raster']) !== rasterIdx) {
      await writeParam(resSpec, rasterIdx);
    }
    const fpsSpec = paramSpecs.get('render.preview_fps');
    if (fpsSpec && Number(state.paramValues['render.preview_fps']) !== fps) {
      await writeParam(fpsSpec, fps);
    }
    syncSettingsControls();
    updateScopeStatus();
    // `rerender` is superseded by `writeParam`'s surface-aware scheduling: a Settings
    // save on Show/Stage must not schedule a hidden Rack render (J15).
    return rerender;
  }

  async function loadSettings() {
    try {
      await applyAppSettings(await invoke('get_settings'), false);
      return true;
    } catch (err) {
      console.warn('get_settings', err);
      logUi(`settings unavailable — ${errText(err)} (using defaults)`);
      return false;
    }
  }

  function settingsOpen() {
    const dlg = $('#settingsDialog');
    return Boolean(dlg && !dlg.hidden);
  }

  function closeSettings() {
    const dlg = $('#settingsDialog');
    if (!dlg) return;
    untrapSheet(dlg);
    dlg.hidden = true;
  }

  async function refreshSettingsAudioDevices() {
    const sel = $('#settingsAudioDevice');
    if (!sel) return;
    const keep = appSettings.audioOutputDevice || '';
    sel.innerHTML = '';
    const dflt = document.createElement('option');
    dflt.value = '';
    dflt.textContent = 'System default';
    sel.appendChild(dflt);
    try {
      const devices = await invoke('live_devices');
      wbp().liveDevices = devices;
      for (const dev of devices) {
        const opt = document.createElement('option');
        opt.value = dev.id;
        opt.textContent = `${dev.name}${dev.isDefault ? ' (default)' : ''}`;
        sel.appendChild(opt);
      }
      const found = keep && devices.some((dev) => dev.id === keep);
      sel.value = found ? keep : '';
      setText('#settingsAudioNote', devices.length
        ? `${devices.length} output device${devices.length === 1 ? '' : 's'}${keep && !found ? ' · saved device not found' : ''}`
        : 'no audio output devices found');
    } catch (err) {
      sel.value = '';
      setText('#settingsAudioNote', `Audio devices unavailable — ${errText(err)}`);
    }
  }

  function openSettings() {
    const dlg = $('#settingsDialog');
    if (!dlg) return;
    syncSettingsControls();
    ensureMidiSettingsUi();
    syncMidiSettingsUi();
    initVideoOutSettingsUi();
    syncVideoOutSettingsUi();
    setText('#settingsStatus', '');
    setText('#settingsAudioNote', '');
    setText('#settingsMidiNote', '');
    dlg.hidden = false;
    trapSheet(dlg);
    refreshSettingsAudioDevices();
    refreshSettingsMidiPorts();
    refreshVideoOutStatus();
  }

  async function saveSettingsFromDialog() {
    const resSel = $('#settingsPreviewRes');
    const fpsIn = $('#settingsPreviewFps');
    const deviceSel = $('#settingsAudioDevice');
    const prevDevice = appSettings.audioOutputDevice;
    const resSpec = paramSpecs.get('render.raster');
    const fpsSpec = paramSpecs.get('render.preview_fps');
    const rasterRaw = resSel && resSel.value;
    const rasterIdx = resSpec && resSpec.discrete && resSpec.discrete.indexOf(String(rasterRaw)) >= 0
      ? resSpec.discrete.indexOf(String(rasterRaw))
      : rasterIndexFor(rasterRaw);
    const fps = clampPreviewFps(fpsIn && fpsIn.value);
    const tailIn = $('#settingsReplayTail');
    const settleIn = $('#settingsReplaySettle');
    const replayTail = tailIn
      ? Math.max(0, Math.min(600, Math.round(Number(tailIn.value) || 0)))
      : replayTailFrames();
    const replaySettle = settleIn
      ? Math.max(0, Math.min(5000, Math.round(Number(settleIn.value) || 0)))
      : replaySettleMs();
    try {
      // The dialog edits the registry params; save_settings persists the resulting
      // values plus the audio device for the next launch.
      if (resSpec && discreteIndex(resSpec, state.paramValues['render.raster']) !== rasterIdx) {
        const saved = await writeParam(resSpec, rasterIdx);
        if (saved === null) {
          setText('#settingsStatus', 'save failed — raster was not applied');
          return;
        }
      }
      if (fpsSpec && Number(state.paramValues['render.preview_fps']) !== fps) {
        const saved = await writeParam(fpsSpec, fps);
        if (saved === null) {
          setText('#settingsStatus', 'save failed — preview fps was not applied');
          return;
        }
      }
      const settings = {
        audioOutputDevice: (deviceSel && deviceSel.value) || null,
        midiInEnabled: Boolean($('#settingsMidiEnable') && $('#settingsMidiEnable').checked),
        midiInPort: ($('#settingsMidiDevice') && $('#settingsMidiDevice').value) || null,
        previewRes: state.preview.res,
        previewFps: state.preview.playFps,
        replayTailFrames: replayTail,
        replaySettleMs: replaySettle,
        videoOut: Boolean($('#settingsVideoOut') && $('#settingsVideoOut').checked),
        videoOutName: normalizeVideoOutName($('#settingsVideoOutName') && $('#settingsVideoOutName').value),
      };
      await invoke('save_settings', { settings });
      appSettings = { ...settings };
      syncSettingsControls();
      syncMidiSettingsUi();
      syncVideoOutSettingsUi();
      refreshVideoOutStatus();
      setText('#settingsStatus', 'saved');
      // A device change while the Rack is audible restarts the play thread on the new
      // output (`rack_play_start` joins the previous run).
      if (prevDevice !== settings.audioOutputDevice && state.playing) restartRackPlayAudio();
    } catch (err) {
      setText('#settingsStatus', `save failed — ${errText(err)}`);
    }
  }

  async function resetSettingsToDefaults() {
    const resSpec = paramSpecs.get('render.raster');
    const fpsSpec = paramSpecs.get('render.preview_fps');
    const prevDevice = appSettings.audioOutputDevice;
    try {
      const resIdx = rasterIndexFor(DEFAULT_SETTINGS.previewRes);
      const fps = clampPreviewFps(DEFAULT_SETTINGS.previewFps);
      if (resSpec && discreteIndex(resSpec, state.paramValues['render.raster']) !== resIdx) {
        await writeParam(resSpec, resIdx);
      }
      if (fpsSpec && Number(state.paramValues['render.preview_fps']) !== fps) {
        await writeParam(fpsSpec, fps);
      }
      const settings = {
        audioOutputDevice: null,
        midiInEnabled: false,
        midiInPort: null,
        previewRes: state.preview.res,
        previewFps: state.preview.playFps,
        replayTailFrames: DEFAULT_SETTINGS.replayTailFrames,
        replaySettleMs: DEFAULT_SETTINGS.replaySettleMs,
        videoOut: false,
        videoOutName: DEFAULT_SETTINGS.videoOutName,
      };
      await invoke('save_settings', { settings });
      appSettings = { ...settings };
      syncSettingsControls();
      syncMidiSettingsUi();
      syncVideoOutSettingsUi();
      refreshVideoOutStatus();
      const sel = $('#settingsAudioDevice');
      if (sel) sel.value = '';
      setText('#settingsStatus', 'reset to defaults');
      if (prevDevice !== null && state.playing) restartRackPlayAudio();
    } catch (err) {
      setText('#settingsStatus', `reset failed — ${errText(err)}`);
    }
  }

  // ───────────────────────────── MIDI CC control ─────────────────────────────
  // The document's bindings (`state.ccBindings`) are the one list: right-click learn,
  // unbind, `osc_open` and `osc_save` all go through it, and every change is mirrored
  // to the backend CC runtime (`midi_bindings`) that applies the CCs at the preview
  // and play ticks. The preview frame header echoes the bound ids whose CC value
  // changed; the echo moves the knob's arc/value without writing the registry back.

  function normalizeCcBindings(list) {
    const out = [];
    for (const raw of (Array.isArray(list) ? list : [])) {
      if (!raw) continue;
      const cc = Number(raw.cc);
      const id = String(raw.param_id != null ? raw.param_id : (raw.paramId != null ? raw.paramId : ''));
      if (!Number.isInteger(cc) || cc < 0 || cc > 127 || !id) continue;
      out.push({ cc, param_id: id });
    }
    return out;
  }

  function ccBindingsPayload() {
    return (state.ccBindings || []).map((b) => ({ cc: b.cc, param_id: b.param_id }));
  }

  function ccBindingForParam(id) {
    return (state.ccBindings || []).find((b) => b.param_id === id) || null;
  }

  // Audio-tap modulators (`Oscillation.tap_modulators`): `{ target, feature, amount,
  // offset }` rows mapping one tap feature (`level` | `low` | `mid` | `high` | `flux`) to
  // a registry parameter. Unknown features and blank targets are dropped; `amount`
  // defaults to 1 and `offset` to 0 (the backend's serde defaults).
  function normalizeTapModulators(list) {
    const features = new Set(['level', 'low', 'mid', 'high', 'flux']);
    const out = [];
    for (const raw of (Array.isArray(list) ? list : [])) {
      if (!raw || typeof raw !== 'object') continue;
      const target = typeof raw.target === 'string' ? raw.target.trim() : '';
      const feature = String(raw.feature || '').toLowerCase();
      if (!target || !features.has(feature)) continue;
      const amount = raw.amount === undefined ? 1 : Number(raw.amount);
      const offset = raw.offset === undefined ? 0 : Number(raw.offset);
      if (!Number.isFinite(amount) || !Number.isFinite(offset)) continue;
      out.push({ target, feature, amount, offset });
    }
    return out;
  }

  function tapModulatorsPayload() {
    return (state.tapModulators || []).map((m) => ({
      target: m.target,
      feature: m.feature,
      amount: m.amount,
      offset: m.offset,
    }));
  }

  // Mirror the bindings to the backend CC runtime; the reply is the validated list.
  async function syncBackendCcBindings() {
    try {
      const saved = await invoke('midi_bindings', { bindings: ccBindingsPayload() });
      if (Array.isArray(saved)) state.ccBindings = normalizeCcBindings(saved);
    } catch (err) {
      logUi(`CC bindings: ${errText(err)}`);
    }
    syncCcMarks();
    renderCcBindings();
  }

  // Replace the document's binding list, refresh the knob sub-marks and the drawer.
  function setCcBindings(list, { push = true } = {}) {
    state.ccBindings = normalizeCcBindings(list);
    ccUi.echo = {};
    syncCcMarks();
    renderCcBindings();
    if (push) syncBackendCcBindings();
  }

  function syncCcMarks() {
    for (const [id, pc] of plateControls) {
      if (pc.kind !== 'knob' || !pc.handle || typeof pc.handle.setSubMark !== 'function') continue;
      const bound = ccBindingForParam(id);
      pc.handle.setSubMark(bound ? `CC ${bound.cc}` : null);
    }
  }

  // Read-only CC BINDINGS list in the `D` drawer (`CC n → id`), newest first.
  function ensureCcBindingsDrawer() {
    if ($('#devSecCc')) return;
    const drawer = $('#devDrawer');
    if (!drawer) return;
    const sec = document.createElement('details');
    sec.className = 'disclosure dev-sec';
    sec.id = 'devSecCc';
    const summary = document.createElement('summary');
    summary.textContent = 'CC BINDINGS';
    sec.appendChild(summary);
    const body = document.createElement('div');
    body.className = 'disclosure-body dev-sec-body';
    const head = document.createElement('div');
    head.className = 'dev-sec-head';
    const title = document.createElement('span');
    title.textContent = 'CC BINDINGS';
    head.appendChild(title);
    const count = document.createElement('span');
    count.className = 'dev-tag';
    count.id = 'ccBindingsCount';
    count.textContent = '0';
    head.appendChild(count);
    body.appendChild(head);
    const list = document.createElement('div');
    list.className = 'cc-bindings';
    list.id = 'ccBindingsList';
    body.appendChild(list);
    sec.appendChild(body);
    sec.addEventListener('toggle', () => {
      ccUi.bindingsOpen = sec.open;
      if (sec.open) renderCcBindings();
    });
    drawer.appendChild(sec);
    renderCcBindings();
  }

  function renderCcBindings() {
    const list = $('#ccBindingsList');
    if (!list) return;
    const bindings = (state.ccBindings || []).slice().sort((a, b) => a.cc - b.cc);
    setText('#ccBindingsCount', String(bindings.length));
    list.innerHTML = '';
    if (!bindings.length) {
      const empty = document.createElement('div');
      empty.className = 'cc-bind-empty';
      empty.textContent = 'no CC bindings — right-click a knob to learn';
      list.appendChild(empty);
      return;
    }
    for (const binding of bindings) {
      const row = document.createElement('div');
      row.className = 'cc-bind-row';
      row.dataset.cc = String(binding.cc);
      row.dataset.paramId = binding.param_id;
      const ccEl = document.createElement('span');
      ccEl.className = 'cc-bind-cc';
      ccEl.textContent = `CC ${binding.cc}`;
      const arrow = document.createElement('span');
      arrow.className = 'cc-bind-arrow';
      arrow.textContent = '→';
      const idEl = document.createElement('span');
      idEl.className = 'cc-bind-id';
      idEl.textContent = binding.param_id;
      row.appendChild(ccEl);
      row.appendChild(arrow);
      row.appendChild(idEl);
      const live = ccUi.echo[binding.param_id];
      if (live != null && Number.isFinite(Number(live))) {
        const val = document.createElement('span');
        val.className = 'cc-bind-val';
        const spec = paramSpecs.get(binding.param_id);
        val.textContent = spec ? formatParamValue(spec, live) : String(live);
        row.appendChild(val);
      }
      list.appendChild(row);
    }
  }

  // A preview frame header's `cc` echo: `[{ id, value }]` for overridden ids whose resolved
  // value changed — a bound CC whose controller moved, or a live OSC `/owb/param` write
  // (the backend only echoes ids a controller holds, so no binding is needed here). The
  // knob follows the value (arc + value slot) and the registry is NOT written back — the
  // backend owns the override at the tick. A signal-class id enters the H2 moving edit
  // state: fast-seek while the controller keeps moving, one exact replay after 300 ms of quiet.
  function applyCcEcho(entries) {
    let changed = false;
    for (const entry of entries) {
      if (!entry) continue;
      const id = String(entry.id || '');
      const value = Number(entry.value);
      if (!id || !Number.isFinite(value)) continue;
      if (ccUi.echo[id] === value) continue;
      ccUi.echo[id] = value;
      changed = true;
      const pc = plateControls.get(id);
      if (pc && pc.kind === 'knob' && pc.handle && typeof pc.handle.setValue === 'function') {
        pc.handle.setValue(value, { raw: true });
      }
      if (state.lcdTarget && state.lcdTarget.kind === 'param' && state.lcdTarget.id === id) {
        const spec = paramSpecs.get(id);
        if (spec) showLcdParam(spec, value);
      }
      // The CC stream drives the H2 moving state without asking for a frame: the
      // backend's CC tick is already re-rendering, fast while the CCs arrive and exact
      // once they stop for 300 ms. The tag shows while the stream is live.
      editState.fastSeekWanted = true;
      editState.exactPending = false;
      editState.exactSentAt = 0;
      editState.fastSeekShown = true;
      updateRackSeekTag();
      updateFlowForId(id);
      if (ccUi.seekTimer) clearTimeout(ccUi.seekTimer);
      ccUi.seekTimer = setTimeout(() => {
        ccUi.seekTimer = 0;
        editState.fastSeekWanted = false;
        editState.fastSeekShown = false;
        updateRackSeekTag();
      }, 300);
    }
    if (changed) renderCcBindings();
  }

  // A live run released its OSC parameter writes on stop: drop the echo display for the
  // ids that are not MIDI-CC bound (a bound id keeps its CC echo) and re-show the
  // document value on those controls — the backend cleared the overrides in the same stop.
  function releaseLiveEcho() {
    let released = false;
    for (const id of Object.keys(ccUi.echo)) {
      if (ccBindingForParam(id)) continue;
      delete ccUi.echo[id];
      released = true;
      const spec = paramSpecs.get(id);
      if (!spec) continue;
      const value = Number(state.paramValues ? state.paramValues[id] : NaN);
      if (Number.isFinite(value)) setParamUiValue(spec, value);
    }
    if (released) renderCcBindings();
  }

  // The document's binding validation messages (mirrors `owb_project::cc`): only a
  // signal-class registry id can be bound; a CC in 20..23 is reserved for the mixer.
  function ccValidationMessage(spec, id) {
    if (!spec) return `midi: cc binding: param_id "${id}" is not a registry parameter`;
    if (spec.class === 'signal') return null;
    return `midi: cc binding: param_id "${id}" is ${spec.class}-class; only signal-class parameters can be bound to a CC`;
  }

  // The status strip truncates around 46 characters: a refusal keeps its point in the
  // strip and the full document message lands in the developer log.
  function shortCcRefusal(full, id, spec) {
    if (/reserved for the mixer/.test(full)) {
      return 'MIDI refused · that CC is reserved for the mixer';
    }
    if (spec && spec.class && spec.class !== 'signal') {
      return `MIDI refused · ${id} not signal-class`;
    }
    return truncateText(full, 46);
  }

  function handleKnobContextMenu(id, spec) {
    // Second right-click on the learning knob cancels; another knob re-targets.
    if (ccUi.learn && ccUi.learn.id === id) {
      cancelCcLearn();
      return;
    }
    if (ccUi.learn) cancelCcLearn(true);
    const bound = ccBindingForParam(id);
    if (bound) {
      const next = (state.ccBindings || []).filter((b) => b.param_id !== id);
      delete ccUi.echo[id];
      state.ccBindings = normalizeCcBindings(next);
      syncCcMarks();
      renderCcBindings();
      syncBackendCcBindings();
      logUi(`MIDI unbound · CC ${bound.cc} → ${id}`);
      return;
    }
    const refused = ccValidationMessage(spec, id);
    if (refused) {
      pushLogError(refused);
      setRackNote(shortCcRefusal(refused, id, spec));
      return;
    }
    startCcLearn(id, spec);
  }

  function startCcLearn(id, spec) {
    if (ccUi.learn) cancelCcLearn(true);
    ccUi.learn = { id, spec };
    const seq = ++ccUi.learnSeq;
    const pc = plateControls.get(id);
    if (pc && pc.handle && typeof pc.handle.setPending === 'function') {
      pc.handle.setPending('LEARN …');
    }
    state.lcdTarget = { kind: 'param', id, spec };
    if (rackUi.lcd) {
      rackUi.lcdIdle = false;
      if (rackUi.lcdIdleTimer) { clearTimeout(rackUi.lcdIdleTimer); rackUi.lcdIdleTimer = 0; }
      rackUi.lcd.setKey(String(id).toUpperCase());
      rackUi.lcd.setValue('move a CC');
      rackUi.lcd.setRight('');
    }
    logUi(`${id} · move a CC`);
    invoke('midi_learn', { id }).then(() => {
      if (seq !== ccUi.learnSeq || !ccUi.learn) return;
      pollCcLearn(seq);
    }).catch((err) => {
      if (seq !== ccUi.learnSeq) return;
      const msg = errText(err);
      cancelCcLearn(true);
      logUi(msg);
    });
  }

  function pollCcLearn(seq) {
    if (seq !== ccUi.learnSeq || !ccUi.learn) return;
    invoke('midi_learn_status').then((status) => {
      if (seq !== ccUi.learnSeq || !ccUi.learn) return;
      if (status && status.result) {
        finishCcLearn(status.result);
        return;
      }
      if (status && status.inputError && !status.inputPort) {
        cancelCcLearn(true);
        logUi(`MIDI IN unavailable — ${status.inputError}`);
        return;
      }
      ccUi.poll = setTimeout(() => pollCcLearn(seq), 60);
    }).catch((err) => {
      if (seq !== ccUi.learnSeq) return;
      cancelCcLearn(true);
      logUi(`MIDI learn: ${errText(err)}`);
    });
  }

  // Clear the learn UI; `silent` keeps the backend arm untouched (used when the
  // backend already completed or refused the learn).
  // The LCD readout returns to its idle state after a learn arm ends without a binding
  // (cancel or refusal): it used to stay on `… move a CC` (B17).
  function restoreLcdIdleAfterLearn() {
    if (!rackUi.lcd) return;
    rackUi.lcdIdle = true;
    if (rackUi.lcdIdleTimer) {
      clearTimeout(rackUi.lcdIdleTimer);
      rackUi.lcdIdleTimer = 0;
    }
    if (state.lcdTarget && state.lcdTarget.kind === 'param') {
      const spec = paramSpecs.get(state.lcdTarget.id);
      if (spec) { showLcdParam(spec, paramValueOf(spec)); return; }
    }
    updateRackLcdFrame();
  }

  function cancelCcLearn(silent = false) {
    const had = ccUi.learn;
    ccUi.learnSeq++;
    if (ccUi.poll) { clearTimeout(ccUi.poll); ccUi.poll = 0; }
    ccUi.learn = null;
    if (!had) return;
    const pc = plateControls.get(had.id);
    if (pc && pc.handle && typeof pc.handle.setPending === 'function') pc.handle.setPending(null);
    // Always disarm the backend arm, even on a silent re-target (B31): a stale arm bound
    // the next CC to the old knob with no UI polling.
    invoke('midi_learn', { id: null }).catch(() => {});
    if (!silent) logUi('MIDI learn cancelled');
    restoreLcdIdleAfterLearn();
  }

  function finishCcLearn(result) {
    const learn = ccUi.learn || {};
    const id = result.paramId || learn.id || '';
    cancelCcLearn(true);
    if (!result.ok) {
      const raw = result.error || `MIDI learn refused${id ? ` for ${id}` : ''}`;
      const ccNum = Number(result.cc);
      let short = truncateText(raw, 46);
      if (/reserved for the mixer/.test(raw) && Number.isInteger(ccNum)) {
        short = `MIDI refused · CC ${ccNum} reserved for the mixer`;
      } else if (/only signal-class/.test(raw)) {
        short = `MIDI refused · ${id} not signal-class`;
      }
      pushLogError(raw);
      setRackNote(short);
      return;
    }
    const cc = Number(result.cc);
    if (!Number.isInteger(cc) || cc < 0 || cc > 127 || !id) {
      logUi('MIDI learn failed — no controller number');
      return;
    }
    // One CC per parameter and one parameter per CC: a relearn replaces both sides.
    const next = (state.ccBindings || []).filter((b) => b.param_id !== id && b.cc !== cc);
    next.push({ cc, param_id: id });
    setCcBindings(next);
    const spec = paramSpecs.get(id);
    if (spec) {
      state.lcdTarget = { kind: 'param', id, spec };
      showLcdParam(spec, paramValueOf(spec));
    }
    logUi(`MIDI learn: CC ${cc} → ${id}`);
  }

  // ── Settings → MIDI IN ──
  // The section is built here (after the AUDIO section) rather than in index.html so
  // the dialog's markup stays untouched; `#settingsMidiEnable` + `#settingsMidiDevice`
  // are persisted with the app settings and the backend applies the choice on save.
  function ensureMidiSettingsUi() {
    if ($('#settingsMidiSection')) return;
    const audioNote = $('#settingsAudioNote');
    const audioSection = audioNote ? audioNote.closest('.settings-section') : null;
    if (!audioSection || !audioSection.parentNode) return;
    const sec = document.createElement('section');
    sec.className = 'settings-section';
    sec.id = 'settingsMidiSection';
    const head = document.createElement('div');
    head.className = 'section-head';
    const title = document.createElement('span');
    title.id = 'settingsMidiHeading';
    title.textContent = 'MIDI IN';
    head.appendChild(title);
    sec.appendChild(head);

    const rowToggle = document.createElement('div');
    rowToggle.className = 'field-row';
    const lblToggle = document.createElement('label');
    lblToggle.className = 'mini-label';
    lblToggle.setAttribute('for', 'settingsMidiEnable');
    lblToggle.textContent = 'CC control';
    const chkWrap = document.createElement('label');
    chkWrap.className = 'settings-check';
    const chk = document.createElement('input');
    chk.type = 'checkbox';
    chk.id = 'settingsMidiEnable';
    const chkText = document.createElement('span');
    chkText.textContent = 'Enable MIDI input';
    chkWrap.appendChild(chk);
    chkWrap.appendChild(chkText);
    rowToggle.appendChild(lblToggle);
    rowToggle.appendChild(chkWrap);
    sec.appendChild(rowToggle);

    const rowDev = document.createElement('div');
    rowDev.className = 'field-row';
    const lblDev = document.createElement('label');
    lblDev.className = 'mini-label';
    lblDev.setAttribute('for', 'settingsMidiDevice');
    lblDev.textContent = 'Input device';
    const sel = document.createElement('select');
    sel.id = 'settingsMidiDevice';
    sel.className = 'select dark';
    const firstOpt = document.createElement('option');
    firstOpt.value = '';
    firstOpt.textContent = 'First available input';
    sel.appendChild(firstOpt);
    rowDev.appendChild(lblDev);
    rowDev.appendChild(sel);
    sec.appendChild(rowDev);

    const rowFoot = document.createElement('div');
    rowFoot.className = 'row gap settings-audio-row';
    const refresh = document.createElement('button');
    refresh.type = 'button';
    refresh.className = 'btn ghost small';
    refresh.id = 'settingsMidiRefresh';
    refresh.textContent = 'Refresh';
    const note = document.createElement('span');
    note.className = 'row-note';
    note.id = 'settingsMidiNote';
    rowFoot.appendChild(refresh);
    rowFoot.appendChild(note);
    sec.appendChild(rowFoot);

    audioSection.parentNode.insertBefore(sec, audioSection.nextSibling);

    chk.addEventListener('change', () => {
      const devSel = $('#settingsMidiDevice');
      if (devSel) devSel.disabled = !chk.checked;
    });
    refresh.addEventListener('click', () => { refreshSettingsMidiPorts(); });
  }

  function syncMidiSettingsUi() {
    ensureMidiSettingsUi();
    const chk = $('#settingsMidiEnable');
    if (chk) chk.checked = Boolean(appSettings.midiInEnabled);
    const sel = $('#settingsMidiDevice');
    if (sel) {
      const want = appSettings.midiInPort || '';
      if (want && !Array.from(sel.options).some((o) => o.value === want)) {
        const opt = document.createElement('option');
        opt.value = want;
        opt.textContent = `${want} (not found)`;
        sel.appendChild(opt);
      }
      sel.value = want;
      sel.disabled = !appSettings.midiInEnabled;
    }
  }

  async function refreshSettingsMidiPorts() {
    ensureMidiSettingsUi();
    const sel = $('#settingsMidiDevice');
    if (!sel) return;
    const keep = appSettings.midiInPort || '';
    sel.innerHTML = '';
    const dflt = document.createElement('option');
    dflt.value = '';
    dflt.textContent = 'First available input';
    sel.appendChild(dflt);
    let ports = [];
    let portsError = null;
    try {
      const res = await invoke('midi_ports');
      ports = (Array.isArray(res) ? res : []).map(String);
    } catch (err) {
      portsError = errText(err);
    }
    for (const name of ports) {
      const opt = document.createElement('option');
      opt.value = name;
      opt.textContent = name;
      sel.appendChild(opt);
    }
    const found = Boolean(keep) && ports.includes(keep);
    if (keep && !found) {
      const opt = document.createElement('option');
      opt.value = keep;
      opt.textContent = `${keep} (not found)`;
      sel.appendChild(opt);
    }
    sel.value = keep;
    sel.disabled = !($('#settingsMidiEnable') && $('#settingsMidiEnable').checked);
    let note;
    if (portsError) note = `MIDI inputs unavailable — ${portsError}`;
    else if (!ports.length) note = 'no MIDI input ports found';
    else note = `${ports.length} input port${ports.length === 1 ? '' : 's'}${keep && !found ? ' · saved port not found' : ''}`;
    try {
      const status = await invoke('midi_learn_status');
      if (status && status.inputError && appSettings.midiInEnabled) {
        note += ` · input error: ${status.inputError}`;
      } else if (status && status.inputPort && appSettings.midiInEnabled) {
        note += ` · open: ${status.inputPort}`;
      }
    } catch (err) { /* status is informational */ }
    setText('#settingsMidiNote', note);
  }

  // ───────────────────────────── render dialog (R) ─────────────────────────────
  // The dialog drives the backend's background render job: `render_start` takes a
  // tagged `RenderJob` (a saved `.owb` timeline, or the Rack's live loop), the dialog
  // polls `render_status` every 120 ms and can stop the job with `render_cancel`.
  // Video needs ffmpeg on PATH (`render_capabilities.ffmpeg`); audio only is always
  // available. Files land on disk (WAV and optionally MP4), nothing comes back over IPC.
  const RENDER_STAGE_LABELS = {
    idle: 'Idle',
    prepare: 'Preparing…',
    audio: 'Audio',
    video: 'Video',
    frame: 'Frame',
    done: 'Done',
    cancelled: 'Cancelled',
    failed: 'Failed',
  };

  const RENDER_LOOP_MAX = 8;

  const renderUi = {
    source: 'rack',   // 'project' (saved .owb) | 'rack' (live loop)
    output: 'av',     // 'av' (WAV + MP4) | 'audio' (WAV only)
    res: 1024,
    fps: 60,
    loops: 1,         // Rack-only repeat count for `motion.loop`
    dest: '',         // picked WAV path; the MP4 path swaps its extension
    ffmpeg: true,     // last `render_capabilities.ffmpeg`
    jobId: 0,         // id the running job returned from `render_start`
    running: false,
    timer: null,      // render_status poll timeout
    last: null,       // last render_status reply applied
  };

  // One gain in dB for the read-only MIXER line: one decimal, typographic minus.
  function formatMixDb(value) {
    const v = Number(value);
    if (!Number.isFinite(v)) return '0.0';
    const abs = Math.abs(v).toFixed(1);
    return v < 0 ? `\u2212${abs}` : abs;
  }

  function renderMixerLineText() {
    const src = renderUi.source === 'project' && renderProjectPath() ? 'project' : 'rack';
    if (src === 'project') return 'mix: per oscillation (document)';
    const mix = state.mix || { source: 'none', path: '', device: '', mute: false };
    let line;
    if (mix.source === 'file' && mix.path) {
      const bed = String(mix.path).split(/[\\/]/).pop();
      line = `B: ${bed} (file) · law ${mixLawName()} · A ${formatMixDb(paramNumber('mix.gain_a', 0))} dB`
        + ` · B ${formatMixDb(paramNumber('mix.gain_b', 0))} dB · xfade ${paramNumber('mix.xfade', 0).toFixed(2)}`;
    } else if (mix.source === 'stream') {
      const dev = (state.mixInputs || []).find((d) => d.id === mix.device);
      const label = mix.device ? ((dev && dev.name) || mix.device) : 'default input';
      line = `B: ${label} (stream) · law ${mixLawName()} · A ${formatMixDb(paramNumber('mix.gain_a', 0))} dB`
        + ` · B ${formatMixDb(paramNumber('mix.gain_b', 0))} dB · xfade ${paramNumber('mix.xfade', 0).toFixed(2)}`;
    } else {
      line = 'B: off';
    }
    if (mix.mute) line += ' · mute on \u2014 output silent';
    return line;
  }

  function syncRenderMixerLine() {
    const el = $('#renderMixerLine');
    if (!el) return;
    const text = renderMixerLineText();
    if (el.textContent !== text) el.textContent = text;
  }

  function renderOpen() {
    const dlg = $('#renderDialog');
    return Boolean(dlg && !dlg.hidden);
  }

  // The Show doc's saved path — the project render reads the file from disk, so an
  // unsaved doc (no path) cannot be rendered from the timeline option.
  function renderProjectPath() {
    const doc = wbp().doc;
    return doc && doc.path ? String(doc.path) : '';
  }

  function renderLook() {
    return state.preview.look === 'oracle' ? 'oracle' : 'scope';
  }

  function paramNumber(id, fallback) {
    const raw = state.paramValues[id];
    if (raw !== undefined && raw !== null && raw !== '') {
      const v = Number(raw);
      if (Number.isFinite(v)) return v;
    }
    const spec = paramSpecs.get(id);
    return spec && Number.isFinite(Number(spec.default)) ? Number(spec.default) : fallback;
  }

  function renderProfileName() {
    const spec = paramSpecs.get('profile.kind');
    const idx = discreteIndex(spec, state.paramValues['profile.kind']);
    const name = spec && spec.discrete && spec.discrete[idx];
    return name || state.preview.profile || 'ideal-dc';
  }

  function renderBaseFrames() {
    const loop = Math.round(Number(state.paramValues['motion.loop']));
    if (Number.isFinite(loop) && loop > 0) return loop;
    return state.motion.loop || 120;
  }

  function renderTotalFrames() {
    return renderBaseFrames() * renderUi.loops;
  }

  function renderMotionOff() {
    const spec = paramSpecs.get('motion.preset');
    const idx = discreteIndex(spec, state.paramValues['motion.preset']);
    return ((spec && spec.discrete && spec.discrete[idx]) || 'off') === 'off';
  }

  // Replace the file name's extension (or add one when there is none).
  function renderSwapExt(path, ext) {
    const s = String(path || '');
    if (!s) return '';
    const slash = Math.max(s.lastIndexOf('/'), s.lastIndexOf('\\'));
    const dot = s.lastIndexOf('.');
    const stem = dot > slash ? s.slice(0, dot) : s;
    return `${stem}.${ext}`;
  }

  function renderOutputs() {
    const dest = renderUi.dest || '';
    // The picker names the WAV; an extensionless pick (or another extension) still
    // renders <stem>.wav + <stem>.mp4, so show that instead of the raw pick.
    const wav = dest ? renderSwapExt(dest, 'wav') : '';
    return {
      wav: wav || null,
      video: dest && renderUi.output === 'av' ? renderSwapExt(dest, 'mp4') : null,
    };
  }

  function setNote(sel, text) {
    const el = $(sel);
    if (!el) return;
    const s = String(text || '');
    if (el.textContent !== s) el.textContent = s;
    el.hidden = !s;
  }

  function syncRenderLoopReadout() {
    const base = renderBaseFrames();
    const loops = renderUi.loops;
    const total = base * loops;
    const fps = renderUi.fps || 60;
    setText('#renderLoopRead', `${base} frames × ${loops} loop${loops === 1 ? '' : 's'} = ${total} frames · ${(total / fps).toFixed(2)} s at ${fps} fps`);
    const offNote = $('#renderMotionNote');
    if (offNote) offNote.hidden = !renderMotionOff();
  }

  function syncRenderOutputFiles() {
    const box = $('#renderOutFiles');
    if (!box) return;
    box.innerHTML = '';
    if (!renderUi.dest) {
      const hint = document.createElement('p');
      hint.className = 'insp-note subtle';
      hint.textContent = 'Choose a destination to enable Render.';
      box.appendChild(hint);
      return;
    }
    const outs = renderOutputs();
    for (const path of [outs.wav, outs.video].filter(Boolean)) {
      const line = document.createElement('div');
      line.className = 'render-file';
      line.textContent = path;
      line.title = path;
      box.appendChild(line);
    }
  }

  function syncRenderDialog() {
    const dlg = $('#renderDialog');
    if (!dlg) return;
    const projectPath = renderProjectPath();
    const projectOk = Boolean(projectPath);
    const src = renderUi.source === 'project' && projectOk ? 'project' : 'rack';
    renderUi.source = src;

    $$('#renderSourceTabs button').forEach((b) => {
      const on = b.dataset.src === src;
      b.classList.toggle('active', on);
      b.setAttribute('aria-selected', on ? 'true' : 'false');
      if (b.dataset.src === 'project') {
        b.disabled = !projectOk || renderUi.running;
        b.title = projectOk ? 'Render the saved .owb whole set' : 'no saved .owb open — open a SEQ project first';
      } else {
        b.disabled = renderUi.running;
      }
    });
    let sourceNote = '';
    if (!projectOk) {
      sourceNote = wbp().doc
        ? 'Save the SEQ first — the timeline render reads the saved .owb file'
        : 'No SEQ project open — open a .owb to render its timeline';
    } else if (wbp().dirty) {
      sourceNote = 'Renders the saved .owb — unsaved SEQ edits are not included';
    }
    setNote('#renderSourceNote', sourceNote);

    const avOk = Boolean(renderUi.ffmpeg);
    const out = renderUi.output === 'av' && avOk ? 'av' : 'audio';
    renderUi.output = out;
    $$('#renderOutTabs button').forEach((b) => {
      const on = b.dataset.out === out;
      b.classList.toggle('active', on);
      b.setAttribute('aria-selected', on ? 'true' : 'false');
      if (b.dataset.out === 'av') {
        b.disabled = !avOk || renderUi.running;
        b.title = avOk ? '' : 'ffmpeg not found on PATH — video export unavailable';
      } else {
        b.disabled = renderUi.running;
      }
    });
    setNote('#renderOutNote', avOk ? '' : 'ffmpeg not found on PATH — video export unavailable');

    const resSel = $('#renderRes');
    if (resSel) {
      setSelectValue(resSel, String(renderUi.res));
      resSel.disabled = renderUi.running;
    }
    const fpsSel = $('#renderFps');
    if (fpsSel) {
      setSelectValue(fpsSel, String(renderUi.fps));
      fpsSel.disabled = renderUi.running;
    }

    const rackBlock = $('#renderRackBlock');
    if (rackBlock) rackBlock.hidden = src !== 'rack';
    syncRenderMixerLine();

    const loopsIn = $('#renderLoops');
    if (loopsIn) {
      if (document.activeElement !== loopsIn) loopsIn.value = String(renderUi.loops);
      loopsIn.disabled = renderUi.running;
    }
    syncRenderLoopReadout();

    const destIn = $('#renderDest');
    if (destIn) {
      destIn.value = renderUi.dest || '';
      destIn.title = renderUi.dest || '';
    }
    const destPick = $('#renderDestPick');
    if (destPick) destPick.disabled = renderUi.running;
    syncRenderOutputFiles();

    const go = $('#renderGo');
    if (go) {
      go.disabled = renderUi.running
        || !renderUi.dest
        || (out === 'av' && !avOk)
        || (src === 'project' && !projectOk);
    }
    const cancel = $('#renderCancel');
    if (cancel) {
      cancel.hidden = !renderUi.running;
      cancel.disabled = !renderUi.running;
    }
    const close = $('#renderClose');
    if (close) close.disabled = renderUi.running;
    const closeX = $('#renderCloseX');
    if (closeX) closeX.disabled = renderUi.running;
    for (const key of [rackUi.renderKey, seqUi.renderKey]) {
      if (key && key.el) key.el.classList.toggle('is-on', renderUi.running);
    }
  }

  function renderStageText(st) {
    const stage = String((st && st.stage) || 'idle');
    const done = Number(st && st.done) || 0;
    const total = Number(st && st.total) || 0;
    if (stage === 'audio') return `Audio · ${done} / ${total} frames`;
    if (stage === 'video') return `Video · ${done} / ${total} frames`;
    return RENDER_STAGE_LABELS[stage] || stage;
  }

  function renderProgress(st) {
    const fill = $('#renderBarFill');
    const track = $('#renderBarTrack');
    const done = Number(st && st.done) || 0;
    const total = Number(st && st.total) || 0;
    const running = Boolean(st && st.running);
    const stage = String((st && st.stage) || 'idle');
    if (fill && track) {
      // No plan yet (total 0) while running: an indeterminate bar, not a fake percent.
      const indet = running && total <= 0;
      track.classList.toggle('indeterminate', indet);
      const pct = total > 0 ? Math.max(0, Math.min(100, (done / total) * 100)) : 0;
      fill.style.width = indet ? '' : `${pct.toFixed(1)}%`;
      fill.classList.toggle('warn', stage === 'failed' || stage === 'cancelled');
    }
    setText('#renderStage', renderStageText(st));
    const elapsedMs = Number(st && st.elapsedMs) || 0;
    setText('#renderElapsed', `${(elapsedMs / 1000).toFixed(1)} s elapsed`);
    let eta = '';
    if (running && done > 0 && total > done) {
      const remain = (elapsedMs / done) * (total - done);
      eta = `ETA ${Math.max(1, Math.ceil(remain / 1000))} s`;
    }
    setText('#renderEta', eta);
    const tag = $('#renderStateTag');
    if (tag) {
      const label = stage === 'failed' ? 'FAILED'
        : stage === 'cancelled' ? 'CANCELLED'
        : stage === 'done' ? 'DONE'
        : running ? 'RUNNING'
        : stage.toUpperCase();
      if (tag.textContent !== label) tag.textContent = label;
    }
  }

  function setRenderResult(text, style) {
    const el = $('#renderResult');
    if (!el) return;
    const s = String(text || '');
    el.hidden = !s;
    el.className = `render-result${style ? ` ${style}` : ''}`;
    if (el.textContent !== s) el.textContent = s;
  }

  function setRenderOutputs(paths) {
    const box = $('#renderOutputs');
    if (!box) return;
    box.innerHTML = '';
    const list = (paths || []).filter(Boolean);
    box.hidden = !list.length;
    for (const path of list) {
      const line = document.createElement('div');
      line.className = 'render-output-line';
      line.textContent = path;
      line.title = path;
      box.appendChild(line);
    }
  }

  function renderSummaryLine(summary) {
    const frames = Number(summary.frames) || 0;
    const seconds = Number(summary.seconds);
    const fps = Number(summary.fps);
    const res = Number(summary.res) || 0;
    const secText = Number.isFinite(seconds) ? seconds.toFixed(2) : '—';
    const fpsText = Number.isFinite(fps) ? String(Math.round(fps * 100) / 100) : '—';
    return `${frames} frames · clip ${secText} s · ${fpsText} fps · ${res}² · ${summary.profile || '—'}`;
  }

  function finishRender(st) {
    renderUi.running = false;
    renderUi.last = st;
    renderProgress(st);
    const stage = String(st.stage || (st.cancelled ? 'cancelled' : 'idle'));
    if (stage === 'done' && st.summary) {
      const declared = [st.summary.wav, st.summary.video, st.summary.png].filter(Boolean);
      const outputs = (st.outputs && st.outputs.length ? st.outputs : declared);
      // The DESTINATION block already lists the planned files; only repeat the written
      // paths here when they differ from what the form asked for.
      const planned = Object.values(renderOutputs()).filter(Boolean);
      const same = outputs.length === planned.length && outputs.every((p, i) => p === planned[i]);
      setRenderResult(renderSummaryLine(st.summary), 'ok');
      setRenderOutputs(same ? [] : outputs);
      logUi(`render done — ${outputs.length} file${outputs.length === 1 ? '' : 's'}`);
    } else if (stage === 'failed') {
      const msg = st.error ? String(st.error) : 'render failed';
      setRenderResult(msg, 'warn');
      setRenderOutputs([]);
      logUi(`render failed — ${msg}`);
    } else if (stage === 'cancelled' || st.cancelled) {
      setRenderResult('Cancelled — no files written', 'muted');
      setRenderOutputs([]);
      logUi('render cancelled');
    } else {
      setRenderResult('', '');
      setRenderOutputs([]);
    }
    syncRenderDialog();
  }

  function renderSchedulePoll(id) {
    if (renderUi.timer) clearTimeout(renderUi.timer);
    renderUi.timer = setTimeout(() => { renderPoll(id); }, 120);
  }

  async function renderPoll(id) {
    renderUi.timer = null;
    if (!renderUi.running) return;
    let st;
    try {
      st = await invoke('render_status');
    } catch (err) {
      renderUi.running = false;
      renderProgress({ stage: 'failed', running: false, done: 0, total: 0, elapsedMs: 0 });
      setRenderResult(`render status unavailable — ${errText(err)}`, 'warn');
      setRenderOutputs([]);
      syncRenderDialog();
      return;
    }
    if (!renderUi.running) return;
    if (!st || Number(st.id) !== Number(id)) {
      // A reply for some other job: ignore it and keep polling for ours.
      if (renderUi.running) renderSchedulePoll(id);
      return;
    }
    renderUi.last = st;
    if (st.running) {
      renderProgress(st);
      renderSchedulePoll(id);
      return;
    }
    finishRender(st);
  }

  function renderJobObject() {
    const outs = renderOutputs();
    const res = Number(renderUi.res) || 1024;
    const fps = Number(renderUi.fps) || 60;
    const look = renderLook();
    if (renderUi.source === 'project') {
      // The document's per-oscillation mixer applies in the engine; the dialog sends no
      // music-bed fields of its own (the bed lives in the oscillation's `mix` block).
      return {
        kind: 'project',
        path: renderProjectPath(),
        wav: outs.wav,
        video: outs.video,
        png: null,
        beat: 0,
        res,
        fps,
        look,
      };
    }
    return {
      kind: 'rack',
      request: rackGraphRequest(),
      frames: renderTotalFrames(),
      res,
      fps,
      look,
      profile: renderProfileName(),
      exposure: paramNumber('look.exposure', 0),
      bloom: paramNumber('look.bloom', 0),
      halo: paramNumber('look.halo', 0),
      persistence: paramNumber('look.persistence', 0),
      wav: outs.wav,
      video: outs.video,
    };
  }

  async function startRender() {
    if (renderUi.running) return;
    if (!renderUi.dest) return;
    if (renderUi.source === 'project' && !renderProjectPath()) return;
    const job = renderJobObject();
    if (renderUi.source === 'rack' && state.customGraph) {
      setRenderResult('custom graph \u2014 preview only (the Rack render uses the plate graph)', 'warn');
      return;
    }
    if (!job.wav && !job.video && !job.png) {
      setRenderResult('nothing to render: choose a destination first', 'warn');
      return;
    }
    renderUi.running = true;
    renderUi.jobId = 0;
    renderUi.last = null;
    setRenderResult('', '');
    setRenderOutputs([]);
    renderProgress({ stage: 'prepare', running: true, done: 0, total: 0, elapsedMs: 0 });
    syncRenderDialog();
    try {
      const id = await invoke('render_start', { job });
      renderUi.jobId = Number(id) || 0;
      renderSchedulePoll(renderUi.jobId);
    } catch (err) {
      // The backend rejects with a message string ('a render is already running', …).
      const msg = errText(err);
      renderUi.running = false;
      renderProgress({ stage: 'failed', running: false, done: 0, total: 0, elapsedMs: 0 });
      setRenderResult(msg, 'warn');
      setRenderOutputs([]);
      syncRenderDialog();
      logUi(`render failed — ${msg}`);
    }
  }

  async function cancelRender() {
    if (!renderUi.running) return;
    try {
      await invoke('render_cancel');
      // The poll picks up the `cancelled` stage; nothing to flip here.
    } catch (err) {
      setRenderResult(errText(err), 'warn');
    }
  }

  function closeRender() {
    if (renderUi.running) return;
    const dlg = $('#renderDialog');
    if (!dlg) return;
    if (renderUi.timer) {
      clearTimeout(renderUi.timer);
      renderUi.timer = null;
    }
    untrapSheet(dlg);
    dlg.hidden = true;
  }

  async function openRender() {
    const dlg = $('#renderDialog');
    if (!dlg) return;
    if (renderOpen()) return;
    renderUi.source = state.workbench && renderProjectPath() ? 'project' : 'rack';
    renderUi.running = false;
    renderUi.last = null;
    renderUi.output = 'av';
    syncRenderDialog();
    renderProgress({ stage: 'idle', running: false, done: 0, total: 0, elapsedMs: 0 });
    setRenderResult('', '');
    setRenderOutputs([]);
    dlg.hidden = false;
    trapSheet(dlg);
    try {
      const caps = await invoke('render_capabilities');
      renderUi.ffmpeg = Boolean(caps && caps.ffmpeg);
    } catch (err) {
      renderUi.ffmpeg = false;
    }
    renderUi.output = renderUi.ffmpeg ? 'av' : 'audio';
    if (renderOpen() && !renderUi.running) syncRenderDialog();
  }

  async function pickRenderDest() {
    try {
      const path = await invoke('pick_save_path', { defaultName: 'owb-render', extension: 'wav' });
      if (!path) return;
      renderUi.dest = path;
      syncRenderDialog();
    } catch (err) {
      setRenderResult(errText(err), 'warn');
    }
  }

  function wireRender() {
    $('#renderCloseX').addEventListener('click', closeRender);
    $('#renderClose').addEventListener('click', closeRender);
    $('#renderDialog').addEventListener('click', (e) => {
      if (e.target === $('#renderDialog')) closeRender();
    });
    $$('#renderSourceTabs button').forEach((b) => {
      b.addEventListener('click', () => {
        if (renderUi.running || b.disabled) return;
        renderUi.source = b.dataset.src === 'project' ? 'project' : 'rack';
        syncRenderDialog();
      });
    });
    $$('#renderOutTabs button').forEach((b) => {
      b.addEventListener('click', () => {
        if (renderUi.running || b.disabled) return;
        renderUi.output = b.dataset.out === 'av' ? 'av' : 'audio';
        syncRenderDialog();
      });
    });
    $('#renderRes').addEventListener('change', (e) => {
      renderUi.res = Number(e.target.value) || 1024;
    });
    $('#renderFps').addEventListener('change', (e) => {
      renderUi.fps = Number(e.target.value) || 60;
      syncRenderLoopReadout();
    });
    $('#renderLoops').addEventListener('input', (e) => {
      const n = Math.round(Number(e.target.value));
      renderUi.loops = Number.isFinite(n) ? Math.max(1, Math.min(RENDER_LOOP_MAX, n)) : 1;
      syncRenderLoopReadout();
    });
    $('#renderLoops').addEventListener('change', (e) => {
      const n = Math.round(Number(e.target.value));
      renderUi.loops = Number.isFinite(n) ? Math.max(1, Math.min(RENDER_LOOP_MAX, n)) : 1;
      e.target.value = String(renderUi.loops);
      syncRenderLoopReadout();
    });
    $('#renderDestPick').addEventListener('click', pickRenderDest);
    $('#renderGo').addEventListener('click', startRender);
    $('#renderCancel').addEventListener('click', cancelRender);
  }

  // ───────────────────────────── rack reset ─────────────────────────────
  function updateRackResetButton() {
    const busy = Boolean(state.busy || rackResetBusy);
    const btn = $('#rackReset');
    if (btn) btn.disabled = busy;
    if (rackUi.resetKey) rackUi.resetKey.setDisabled(busy);
  }

  async function resetRackParams() {
    if (!state.booted || rackResetBusy || state.busy) return;
    rackResetBusy = true;
    updateRackResetButton();
    try {
      const values = await invoke('reset_params');
      state.paramValues = { ...values };
      applyParamValues(state.paramValues);
      seedRenderState(state.paramValues);
      syncMixUi();
      clearExactTimer();
      editState.fastSeekWanted = false;
      editState.fastSeekShown = false;
      editState.exactPending = true;
      editState.exactSentAt = 0;
      updateRackSeekTag();
      state.lcdTarget = { kind: 'text' };
      markRackChange({ id: 'source.text', policyOnly: true, delay: 0 });
      logUi('rack reset to defaults');
    } catch (err) {
      const msg = (err && err.message) || String(err);
      showError(msg);
      logUi(`reset_params: ${msg}`);
    } finally {
      rackResetBusy = false;
      updateRackResetButton();
    }
  }

  // "Reset Look defaults" (E key + Settings SCREEN): touch only the four look.*
  // ids, each through writeParam so the clamp/sequence guard/failure chip apply.
  async function resetLookDefaults() {
    if (!state.booted) return;
    for (const id of ['look.exposure', 'look.bloom', 'look.halo', 'look.persistence']) {
      const spec = paramSpecs.get(id);
      if (!spec) continue;
      await writeParam(spec, spec.default);
    }
    if (rackSurfaceVisible()) scheduleRender(20);
    logUi('look reset to defaults');
  }

  function wireControls() {
    // Source type is the plate rocker in panel A (`rackSourceRocker`); the text source
    // is edited through the LCD / Glyph slot. No source tabs or textarea remain.

    // Static screen controls: views over the registry params (`look.kind`,
    // `profile.kind`) — every edit goes through `writeParam`, and their displays are
    // refreshed by `syncStaticControl` (C4/J7). Raster and preview fps live in the
    // Settings dialog only (`render.raster`, `render.preview_fps`).
    $('#selProfile').addEventListener('change', (e) => {
      const spec = paramSpecs.get('profile.kind');
      if (!spec || !spec.discrete) return;
      const idx = spec.discrete.indexOf(e.target.value);
      if (idx >= 0) writeParam(spec, idx);
    });
    $$('#lookTabs button').forEach((b) => {
      b.addEventListener('click', () => {
        const spec = paramSpecs.get('look.kind');
        if (!spec || !spec.discrete) return;
        const idx = spec.discrete.indexOf(b.dataset.look);
        if (idx >= 0) writeParam(spec, idx);
      });
    });

    // Tube / Look defaults: the four look.* ids only, via the registry defaults (no
    // duplicated 3.6 / 0.35 / 0.06 / 0.04 constants). The E panel LOOK DEFAULTS key
    // calls the same function.
    const tubeReset = $('#btnTubeReset');
    if (tubeReset) tubeReset.addEventListener('click', resetLookDefaults);

    // View tabs (in the developer drawer since ): the debug pane is no longer a
    // sibling of the scope, so `scope` hides it instead of the CSS mode class doing it.
    $$('#viewTabs button').forEach((b) => {
      b.addEventListener('click', () => {
        $$('#viewTabs button').forEach((x) => x.classList.toggle('active', x === b));
        state.view = b.dataset.view;
        const paneDebug = $('#paneDebug');
        if (paneDebug) paneDebug.hidden = state.view === 'scope';
        requestAnimationFrame(() => drawDebug());
      });
    });

    // Inspector tabs: retired in . The Analyze/Tube/Project panes were split into
    // the drawer's own sections (`devSecTimings` … `devSecShow`) and the Graph JSON
    // section's toggle refreshes `#projectJson` (what the Project tab click used to do).

    // Transport (step/reset are keyboard-only: ← → Home; prev/next keys are on the plate)
    $('#btnPlay').addEventListener('click', togglePlay);
    const prevBtn = $('#rackPrev');
    if (prevBtn) prevBtn.addEventListener('click', () => stepFrame(-1));
    const nextBtn = $('#rackNext');
    if (nextBtn) nextBtn.addEventListener('click', () => stepFrame(1));
    $('#timeline').addEventListener('input', (e) => {
      if (state.playing) stopPlay(false);
      noteTransportMove();
      state.frame = Number(e.target.value);
      updateTransport();
      scheduleRender(15);
    });

    // Open / Save / Export PNG / Render / Settings all live on the plate nameplate
    // keys and the keyboard map (`?`); the old header buttons are gone.

    // `?` overlay: Esc / × / click outside close it.
    $('#helpClose').addEventListener('click', () => setHelpOverlay(false));
    $('#helpOverlay').addEventListener('click', (e) => {
      if (e.target === $('#helpOverlay')) setHelpOverlay(false);
    });

    // Settings dialog: Save / Reset, × / Escape and backdrop click; opened by `S`.
    const settingsCloseX = $('#settingsCloseX');
    if (settingsCloseX) settingsCloseX.addEventListener('click', closeSettings);
    $('#settingsDialog').addEventListener('click', (e) => {
      if (e.target === $('#settingsDialog')) closeSettings();
    });
    $('#settingsAudioRefresh').addEventListener('click', refreshSettingsAudioDevices);
    $('#settingsPreviewFps').addEventListener('input', (e) => {
      setText('#settingsPreviewFpsValue', String(clampPreviewFps(e.target.value)));
    });
    $('#settingsReplaySettle').addEventListener('input', (e) => {
      const v = Math.max(0, Math.min(5000, Math.round(Number(e.target.value) || 0)));
      setText('#settingsReplaySettleValue', String(v));
    });
    $('#settingsSave').addEventListener('click', saveSettingsFromDialog);
    $('#settingsReset').addEventListener('click', resetSettingsToDefaults);
    // #rackReset is a plate keycap wired in buildRackShell (onClick -> resetRackParams).

    // `D` developer drawer: the plate DEV key and its × close it.
    $('#devClose').addEventListener('click', () => setDevDrawer(false));

    // Drawer sections are collapsible `<details>`: the debug canvas re-measures
    // when its section opens (it was display:none while closed), and the Graph JSON
    // section refreshes the textarea from the live graph on open — the Project tab
    // click used to do that before the inspector was split into sections.
    const devSecDebug = $('#devSecDebug');
    if (devSecDebug) {
      devSecDebug.addEventListener('toggle', () => {
        if (!devSecDebug.open) return;
        debugVis.rectCssW = 0;
        debugVis.rectCssH = 0;
        requestAnimationFrame(() => drawDebug());
        // Re-fetch the trace once when the section opens inside an open drawer.
        if (state.booted && !state.playing && !(state.lastResp && state.lastResp.debug)) {
          refreshDebugTrace();
        }
      });
    }
    const devSecGraphJson = $('#devSecGraphJson');
    if (devSecGraphJson) {
      devSecGraphJson.addEventListener('toggle', () => {
        if (devSecGraphJson.open) updateJsonPreview(true);
      });
    }
    const devSecSession = $('#devSecSession');
    if (devSecSession) {
      devSecSession.addEventListener('toggle', () => {
        if (devSecSession.open) renderLogs();
      });
    }

    $('#btnPickSource').addEventListener('click', pickSource);
    const mixPick = $('#rackMixPick');
    if (mixPick) mixPick.addEventListener('click', pickMixFile);
    const mixClear = $('#rackMixClear');
    if (mixClear) mixClear.addEventListener('click', clearMixFile);
    const mixDevice = $('#rackMixDevice');
    if (mixDevice) mixDevice.addEventListener('change', (e) => setMixDevice(e.target.value));
    const mixDeviceRefresh = $('#rackMixDeviceRefresh');
    if (mixDeviceRefresh) mixDeviceRefresh.addEventListener('click', () => {
      loadMixInputs(false).catch((err) => logUi(`audio inputs failed \u2014 ${errText(err)}`));
    });
    const fileDrop = $('#fileDrop');
    if (fileDrop) {
      const stop = (e) => { e.preventDefault(); e.stopPropagation(); };
      fileDrop.addEventListener('dragenter', (e) => { stop(e); fileDrop.classList.add('is-drag'); });
      fileDrop.addEventListener('dragover', (e) => { stop(e); fileDrop.classList.add('is-drag'); });
      fileDrop.addEventListener('dragleave', (e) => { stop(e); fileDrop.classList.remove('is-drag'); });
      fileDrop.addEventListener('drop', (e) => {
        stop(e);
        fileDrop.classList.remove('is-drag');
        const file = e.dataTransfer && e.dataTransfer.files && e.dataTransfer.files[0];
        const path = (file && file.path) || (e.dataTransfer && e.dataTransfer.getData('text/plain')) || '';
        if (path) applyPickedSource(String(path).trim().replace(/^file:\/\//, ''));
      });
    }
    $('#errorClose').addEventListener('click', () => {
      hideError();
      if (!state.lastError) setRunState('ready', 'READY');
    });

    // Project tab
    $('#btnApplyJson').addEventListener('click', applyJson);
    $('#btnRebuildRack').addEventListener('click', () => {
      state.customGraph = null;
      state.rackError = null;
      state.projectPath = null;
      state.projectName = 'untitled.owbproj';
      state.rackDirty = true;
      setProjectMode();
      state.frame = 0;
      updateTransport();
      renderNow();
    });
    $('#btnCopyJson').addEventListener('click', async () => {
      try {
        await navigator.clipboard.writeText($('#projectJson').value);
        logUi('Graph JSON copied to clipboard');
      } catch {
        $('#projectJson').select();
        logUi('Select + copy the JSON manually');
      }
    });

    // Debug hover / resize
    const canvas = $('#debugCanvas');
    canvas.addEventListener('mousemove', debugHover);
    canvas.addEventListener('mouseleave', () => {
      debugVis.hover = -1;
      $('#debugTooltip').hidden = true;
      drawDebug();
    });
    // Keep the cached debug-pane size fresh without ever reading layout on the
    // draw path; resize → cache + one rAF draw (coalesces bursts of entries).
    const ro = new ResizeObserver((entries) => {
      const entry = entries[entries.length - 1];
      if (!entry) return;
      // borderBoxSize matches what drawDebug used to read from
      // getBoundingClientRect (`.debug-wrap` has a 1px border, no padding).
      const box = entry.borderBoxSize && (entry.borderBoxSize[0] || entry.borderBoxSize);
      debugVis.rectCssW = box ? box.inlineSize : entry.contentRect.width;
      debugVis.rectCssH = box ? box.blockSize : entry.contentRect.height;
      requestAnimationFrame(drawDebug);
    });
    ro.observe($('.debug-wrap'));
    // A window resize can change the pane without a wrap entry (and DPR moves
    // with the monitor): drop the cache and let the next draw re-measure.
    window.addEventListener('resize', () => {
      debugVis.rectCssW = 0;
      debugVis.rectCssH = 0;
      requestAnimationFrame(drawDebug);
    });

    // Unsaved Show edits warn before the window closes too (J5; no-op when clean).
    window.addEventListener('beforeunload', (e) => {
      // Closing the window stops the audible Rack play thread (best effort: the process
      // exit drops the thread too).
      if (state.rackPlay.running) {
        state.rackPlay.running = false;
        invoke('rack_play_stop').catch(() => {});
      }
      if (!wbp().dirty) return;
      e.preventDefault();
      e.returnValue = '';
    });

    // Keyboard shortcuts (do not steal typing)
    window.addEventListener('keydown', (e) => {
      const tag = (e.target && e.target.tagName) || '';
      // Esc: close the overlay, else the Export menu, else the drawer, else leave the
      // Stage, else blur a field.
      if (e.key === 'Escape') {
        if (ccUi.learn) { e.preventDefault(); cancelCcLearn(); }
        else if (motionSheetOpen()) { e.preventDefault(); closeMotionSheet(); }
        else if (renderOpen()) { e.preventDefault(); closeRender(); }
        else if (settingsOpen()) { e.preventDefault(); closeSettings(); }
        else if (helpOpen()) { e.preventDefault(); setHelpOverlay(false); }
        else if (trigSheetOpen()) { e.preventDefault(); setTrigSheet(false); }
        else if (drawerOpen) { e.preventDefault(); setDevDrawer(false); }
        else if (state.stage.active) { e.preventDefault(); exitStage(); }
        else if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') e.target.blur();
        return;
      }
      // Range sliders are not typing fields: shortcuts keep working while one is focused
      // (B15). Text inputs, selects and modifiers still guard typing.
      const isRange = tag === 'INPUT' && e.target && e.target.type === 'range';
      if (!isRange && (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT')) return;
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      // Space is the transport key on every surface: a focused button/keycap/role=button
      // must not swallow it (the native Space activation is prevented below). Text
      // fields keep Space for typing; Esc blurs them.
      // Any key in Stage brings the HUD back (H itself is the toggle and must not
      // reset it first).
      if (state.stage.active && e.code !== 'KeyH') noteStageInput();
      // `?` opens the keyboard map; `D` the developer drawer; `E` the Export menu.
      if (e.key === '?' || (e.code === 'Slash' && e.shiftKey)) {
        e.preventDefault();
        // Key Map opens from the base layer only: stacking it over Settings/Render left
        // Esc closing the wrong sheet (B07).
        if (!helpOpen() && (settingsOpen() || renderOpen() || trigSheetOpen() || motionSheetOpen())) return;
        setHelpOverlay(!helpOpen());
        return;
      }
      // The modal overlay owns the keyboard while it is up (`?` / `Esc` close it above).
      if (helpOpen() || settingsOpen() || renderOpen() || trigSheetOpen() || motionSheetOpen()) return;
      // Stage owns the keyboard while it is up: none of these fall through to the
      // Show/Rack branches below (no double-fire).
      if (state.stage.active) {
        if (e.code === 'KeyD' && !e.shiftKey) {
          e.preventDefault();
          setDevDrawer(!drawerOpen);
        } else if (e.code === 'KeyH' && !e.shiftKey) {
          e.preventDefault();
          toggleStageHud();
        } else if (e.code === 'KeyF' && !e.shiftKey) {
          e.preventDefault();
          toggleStageFullscreen();
        } else if (state.stage.prev === 'rack') {
          // Rack full-screen preview (U7): the same transport keys as the Rack itself.
          if (e.code === 'Space') {
            e.preventDefault();
            togglePlay();
          } else if (e.code === 'ArrowLeft') {
            e.preventDefault();
            stepFrame(-1);
          } else if (e.code === 'ArrowRight') {
            e.preventDefault();
            stepFrame(1);
          } else if (e.code === 'Home') {
            e.preventDefault();
            if (state.playing) stopPlay(false);
            resetFrame();
          } else if (e.code === 'KeyM' && !e.shiftKey) {
            e.preventDefault();
            toggleMute();
          }
        } else if (e.code === 'Space') {
          e.preventDefault();
          wbTogglePlay();
        } else if (e.code === 'ArrowLeft') {
          e.preventDefault();
          stageStepCue(-1);
        } else if (e.code === 'ArrowRight') {
          e.preventDefault();
          stageStepCue(1);
        } else if (e.code === 'Home') {
          e.preventDefault();
          seekBeat(0);
        } else if (e.code === 'KeyG' && !e.shiftKey) {
          e.preventDefault();
          if (liveActive()) wbLiveStop(true);
          else wbLiveStart();
        } else if (/^Digit[1-9]$/.test(e.code) && !e.shiftKey) {
          e.preventDefault();
          stageJumpCue(Number(e.code.slice(5)) - 1);
        }
        return;
      }
      // `F` enters the Stage from Rack or Show (U7: full-screen preview on both).
      if (e.code === 'KeyF' && !e.shiftKey) {
        e.preventDefault();
        enterStage(state.workbench ? 'show' : 'rack');
        return;
      }
      if (e.code === 'KeyD' && !e.shiftKey) {
        e.preventDefault();
        setDevDrawer(!drawerOpen);
        return;
      }
      if (e.code === 'KeyE' && !e.shiftKey) {
        e.preventDefault();
        exportPng();
        return;
      }
      if (e.code === 'KeyR' && !e.shiftKey) {
        e.preventDefault();
        openRender();
        return;
      }
      // Rack keyboard map: L toggles the loop, M the output mute, S opens Settings.
      if (e.code === 'KeyL' && !e.shiftKey) {
        e.preventDefault();
        if (state.workbench) { if (!liveActive()) toggleWbLoop(); }
        else toggleLoop();
        return;
      }
      if (e.code === 'KeyM' && !e.shiftKey) {
        e.preventDefault();
        if (!state.workbench) toggleMute();
        return;
      }
      if (e.code === 'KeyS' && !e.shiftKey) {
        e.preventDefault();
        openSettings();
        return;
      }
      // C12: `1` / `2` switch surface (Rack / Show), matching the surface toggle.
      if (e.code === 'Digit1' && !e.shiftKey) {
        e.preventDefault();
        switchSurface('rack');
        return;
      }
      if (e.code === 'Digit2' && !e.shiftKey) {
        e.preventDefault();
        switchSurface('show');
        return;
      }
      // The project workbench (#30) owns the same keys while it is the visible screen.
      if (state.workbench) {
        // The live run owns the transport: cue seeking / jumping is refused while LIVE
        // (B25); Space still reaches wbTogglePlay (start/stop).
        if (liveActive() && (e.code === 'ArrowLeft' || e.code === 'ArrowRight' || e.code === 'Home' || /^Digit[3-9]$/.test(e.code))) {
          e.preventDefault();
          return;
        }
        if (e.code === 'Space') {
          e.preventDefault();
          wbTogglePlay();
        } else if (e.code === 'ArrowLeft') {
          e.preventDefault();
          seekBeat(wbp().beat - 1);
        } else if (e.code === 'ArrowRight') {
          e.preventDefault();
          seekBeat(wbp().beat + 1);
        } else if (e.code === 'Home') {
          e.preventDefault();
          seekBeat(0);
        } else if (e.code === 'KeyG' && !e.shiftKey) {
          e.preventDefault();
          if (liveActive()) wbLiveStop(true);
          else wbLiveStart();
        } else if (/^Digit[3-9]$/.test(e.code) && !e.shiftKey) {
          // 1 / 2 switch surface (above); 3..9 jump to that cue number on SEQ.
          e.preventDefault();
          selectCue(Number(e.code.slice(5)) - 1);
        }
        return;
      }
      if (e.code === 'Space') {
        e.preventDefault();
        togglePlay();
      } else if (e.code === 'ArrowLeft') {
        e.preventDefault();
        stepFrame(-1);
      } else if (e.code === 'ArrowRight') {
        e.preventDefault();
        stepFrame(1);
      } else if (e.code === 'Home') {
        e.preventDefault();
        if (state.playing) stopPlay(false);
        resetFrame();
      }
    });
  }

  // Switch the visible surface (C12 `1`/`2`): leaving Show asks before discarding
  // unsaved edits, entering Show does not reload the open document.
  function switchSurface(surface) {
    if (state.stage.active) exitStage();
    if (surface === 'show') {
      if (state.workbench) return;
      setWorkbench(true);
    } else {
      if (!state.workbench) return;
      if (!confirmDiscard()) return;
      setWorkbench(false);
    }
    // The rocker that asked for the switch lives on the surface that just hid: move
    // focus to the new surface's rocker so the keyboard path stays on the control (B39).
    requestAnimationFrame(() => {
      const next = surface === 'show' ? seqUi.rocker : rackUi.rocker;
      if (next && typeof next.focus === 'function') next.focus();
    });
  }

  function updateTransport(scopeResp = state.lastShown || state.lastResp || null) {
    const playBtn = $('#btnPlay');
    const playIcon = $('#iconPlay');
    const pauseIcon = $('#iconPause');
    if (playIcon && pauseIcon) {
      playIcon.hidden = state.playing;
      pauseIcon.hidden = !state.playing;
    }
    if (playBtn) {
      playBtn.classList.toggle('playing', state.playing);
      playBtn.setAttribute('aria-label', state.playing ? 'Pause' : 'Play');
    }
    const total = Math.max(1, Number(state.motion.loop) || 1);
    const tl = $('#timeline');
    if (tl) {
      const maxV = String(total - 1);
      if (tl.max !== maxV) tl.max = maxV;
      if (Number(tl.value) !== state.frame) tl.value = String(state.frame);
    }
    const ratio = total > 1 ? Math.min(1, Math.max(0, state.frame / (total - 1))) : 0;
    const pct = `${(ratio * 100).toFixed(2)}%`;
    const fill = $('#rkScrubFill');
    if (fill && fill.style.width !== pct) fill.style.width = pct;
    const thumb = $('#rkScrubThumb');
    if (thumb && thumb.style.left !== pct) thumb.style.left = pct;
    const resp = scopeResp;
    const fps = resp ? Number(resp.scopeFps) : 0;
    setText('#frameReadout', `FRAME ${String(state.frame).padStart(3, '0')} / ${total - 1}`);
    const timeText = `${fps ? (state.frame / fps).toFixed(3) : '0.000'} S · ${fps ? fps.toFixed(2) : '—'} HZ SCOPE · ${sampleBudget()} SMP @ 96 KHZ`;
    setText('#timeReadout', timeText);
    updateChin(resp);
    updateScopeStatus(resp);
    if (rackUi.lcdIdle && !state.playing) updateRackLcdFrame();
    if (state.stage.active) updateStageHud();
  }

  // ───────────────────────────── files / project actions ─────────────────────────────
  function setFileInfo(path) {
    state.filePath = path || '';
    state.fileExt = sourceExt(state.filePath);
    const info = IMPORT_KINDS[state.fileExt];
    const kind = $('#fileKindBadge');
    if (kind) kind.textContent = info ? info[1] : '?';
    const base = state.filePath ? state.filePath.split(/[\\/]/).pop() : 'No file selected';
    const pathEl = $('#filePath');
    if (pathEl) {
      pathEl.textContent = truncateText(base, 22);
      pathEl.title = state.filePath || '';
    }
    updateRackContext();
    updateRackFacts();
  }

  // Shared by the picker and the file drop target. Applies the picked source, switches
  // panel A to File, and restarts the Rack render (or reports an unsupported suffix).
  function applyPickedSource(path) {
    const ext = sourceExt(path);
    if (!IMPORT_KINDS[ext]) {
      showError(`Unsupported source extension ".${ext}" — expected SVG, DXF, G-code, mesh, raster or CSV`, 'A');
      return false;
    }
    setFileInfo(path);
    state.sourceMode = 'file';
    state.lcdTarget = null;
    hideError();
    syncSourceUi();
    state.frame = 0;
    updateTransport();
    state.customGraph = null;
    state.rackDirty = true;
    if (state.rackOsc) state.rackOsc.dirty = true;
    setProjectMode();
    // give the project a source-derived name when it is still untitled
    if (state.projectName === 'untitled.owbproj') {
      state.projectName = path.split(/[\\/]/).pop() + '.owbproj';
      setProjectMode();
    }
    updateRackEmptyState();
    renderNow();
    return true;
  }

  async function pickSource() {
    try {
      const path = await invoke('pick_file', { kind: 'source' });
      if (!path) return;
      applyPickedSource(path);
    } catch (err) {
      showError((err && err.message) || String(err), 'A');
    }
  }

  // ── `.osc` documents: build from live Rack state, restore into it ──
  function pathDir(path) {
    const s = String(path || '');
    const i = Math.max(s.lastIndexOf('/'), s.lastIndexOf('\\'));
    return i >= 0 ? s.slice(0, i) : '';
  }

  // A bed inside the `.osc` file's directory is stored document-relative
  // (`docs/rack-mixer.md` §6); anything else stays absolute. The app's state always
  // holds the resolved path so the preview and the play thread can open it.
  function oscRelativeBed(bedPath, docPath) {
    const bed = String(bedPath || '');
    const dir = pathDir(docPath);
    if (!bed || !dir) return bed;
    const sep = dir.includes('\\') && !dir.includes('/') ? '\\' : '/';
    const norm = (s) => s.replace(/[\\/]+/g, sep);
    const b = norm(bed);
    const d = norm(dir).replace(/[\\/]+$/, '');
    if (b.startsWith(d + sep)) return b.slice(d.length + 1);
    return bed;
  }

  function oscResolveBed(bedPath, docPath) {
    const bed = String(bedPath || '');
    if (!bed || /^([A-Za-z]:[\\/]|[\\/])/.test(bed)) return bed;
    const dir = pathDir(docPath);
    if (!dir) return bed;
    const sep = dir.includes('\\') && !dir.includes('/') ? '\\' : '/';
    return dir.replace(/[\\/]+$/, '') + sep + bed.replace(/[\\/]+/g, sep);
  }

  function oscStem(path) {
    const base = String(path || '').split(/[\\/]/).pop() || '';
    const i = base.lastIndexOf('.');
    return (i > 0 ? base.slice(0, i) : base) || 'rack';
  }

  function oscPresetName() {
    const spec = paramSpecs.get('motion.preset');
    if (!spec || !spec.discrete || !spec.discrete.length) return 'off';
    return String(spec.discrete[discreteIndex(spec, state.paramValues['motion.preset'])] || 'off');
  }

  // The document's motion block is the canonical `MotionSpec` (`preset` + numbers +
  // `tracks`); the legacy four-mode collapse lives in the backend now.

  function oscSaveDefaultName() {
    const base = state.projectName && state.projectName !== 'untitled.owbproj'
      ? state.projectName
      : 'untitled';
    return renderSwapExt(base, 'osc');
  }

  // `OscLook.slow_tau_ms` has no registry id (the Rack has no knob for it), so the value a
  // document was loaded with is the only one the Rack can write back; `OscLook::default`'s
  // 50 ms stands in only for an instrument that never had a document (a fresh `.osc` save).
  const OSC_SLOW_TAU_MS_DEFAULT = 50;

  // Record the document fields the Rack does not model, so `buildOscillation` writes them
  // back unchanged: `look.slow_tau_ms` (`slowTauMs`), whether the oscillation had a `mix`
  // block at all, and the mixer state it was loaded with (a mixer *edit* is what licenses
  // writing a block into an oscillation that had none).
  function noteRackOrigin(slowTauMs, mix) {
    const tau = slowTauMs == null ? NaN : Number(slowTauMs);
    state.rackOrigin = {
      slowTauMs: Number.isFinite(tau) ? tau : null,
      hasMix: Boolean(mix),
      mixKey: mixerKey(),
    };
  }

  // The Rack is a fresh instrument (no document behind it): the write-back falls back to the
  // `OscLook` / absent-mix defaults.
  function clearRackOrigin() {
    state.rackOrigin = { slowTauMs: null, hasMix: false, mixKey: null };
  }

  // The Rack's mixer state as one comparable string: the document's source/path/device/mute
  // plus the four mixer registry ids (`mix.law` rides in as its name).
  function mixerKey() {
    return JSON.stringify([
      state.mix.source,
      state.mix.path || '',
      state.mix.device || '',
      Boolean(state.mix.mute),
      mixLawName(),
      paramNumber('mix.gain_a', 0),
      paramNumber('mix.gain_b', 0),
      paramNumber('mix.xfade', 0),
    ]);
  }

  // The mixer state that an absent `Oscillation.mix` block means: source `none`, no bed or
  // device, unmuted, 0 dB gains and xfade 0. A fresh instrument writes a block only when the
  // mixer is off that default; a loaded document compares against its own load-time state.
  function mixStateIsDefault() {
    const mix = state.mix || {};
    const source = mix.source === 'file' || mix.source === 'stream' ? mix.source : 'none';
    if (source !== 'none' || mix.path || mix.device || Boolean(mix.mute)) return false;
    return ['mix.gain_a', 'mix.gain_b', 'mix.xfade'].every((id) => paramNumber(id, 0) === 0);
  }

  async function buildOscillation(path) {
    let graph;
    if (state.customGraph) {
      graph = JSON.parse(JSON.stringify(state.customGraph));
    } else {
      const req = { ...rackGraphRequest(), frame: 0 };
      graph = JSON.parse(await invoke('rack_graph', { req }));
    }
    const origin = state.rackOrigin || {};
    const slowTauMs = origin.slowTauMs != null && Number.isFinite(Number(origin.slowTauMs))
      ? Number(origin.slowTauMs)
      : OSC_SLOW_TAU_MS_DEFAULT;
    const oscillation = {
      name: oscStem(path),
      profile: renderProfileName(),
      graph,
      motion: {
        preset: oscPresetName(),
        period_beats: paramNumber('motion.period_beats', 2),
        amp: paramNumber('motion.amp', 0.1),
        phase: paramNumber('motion.phase', 0),
        // The `custom` preset's own tracks (`MotionSpec.tracks`): written as they are and
        // re-read identical on open (`docs/live.md` Motion).
        tracks: state.motionTracks,
      },
      look: {
        exposure: paramNumber('look.exposure', 3.6),
        bloom: paramNumber('look.bloom', 0.35),
        halo: paramNumber('look.halo', 0.06),
        slow_frac: paramNumber('look.persistence', 0.04),
        // The bound oscillation's own slow tail, not the default: a knob edit must not
        // rewrite a stored look value the Rack cannot show or edit.
        slow_tau_ms: slowTauMs,
      },
      // The document's MIDI CC bindings travel with the `.osc` (`Oscillation.cc_bindings`);
      // an empty list is omitted by the backend (`skip_serializing_if`).
      cc_bindings: ccBindingsPayload(),
      // The audio-tap modulators ride in `Oscillation.tap_modulators` the same way.
      tap_modulators: tapModulatorsPayload(),
    };
    // `mix` is `Option<OscMix>`: materialising the all-off default would be a document edit
    // of its own. Write it only when the oscillation already had one or the Rack's mixer
    // was actually set since the document was loaded.
    const mixerSet = origin.mixKey == null
      ? !mixStateIsDefault()
      : origin.mixKey !== mixerKey();
    if (origin.hasMix || mixerSet) {
      oscillation.mix = {
        source: state.mix.source,
        path: state.mix.path ? oscRelativeBed(state.mix.path, path) : null,
        device: state.mix.device || null,
        law: mixLawName(),
        gain_a: paramNumber('mix.gain_a', 0),
        gain_b: paramNumber('mix.gain_b', 0),
        xfade: paramNumber('mix.xfade', 0),
        mute: Boolean(state.mix.mute),
      };
    }
    return oscillation;
  }

  // A registry write while restoring a document: `set_param` through the backend store
  // and the UI without marking a Rack edit (the opened graph owns the render).
  async function setParamSilent(id, value) {
    const spec = paramSpecs.get(id);
    const v = Number(value);
    if (!spec || !Number.isFinite(v)) return;
    try {
      const clamped = await invoke('set_param', { id, value: v });
      state.paramValues[id] = clamped;
      setParamUiValue(spec, clamped);
      applyParamToRenderState(id, clamped);
    } catch (err) {
      console.warn(`set_param ${id}`, err);
    }
  }

  async function applyOscParams(osc, mix) {
    const profileSpec = paramSpecs.get('profile.kind');
    if (profileSpec && profileSpec.discrete && osc.profile) {
      const idx = profileSpec.discrete.indexOf(String(osc.profile));
      if (idx >= 0) await setParamSilent('profile.kind', idx);
    }
    const look = osc.look || {};
    for (const [id, v] of [
      ['look.exposure', look.exposure],
      ['look.bloom', look.bloom],
      ['look.halo', look.halo],
      ['look.persistence', look.slow_frac],
    ]) {
      if (v !== undefined && v !== null && Number.isFinite(Number(v))) await setParamSilent(id, Number(v));
    }
    const motion = osc.motion || {};
    const presetSpec = paramSpecs.get('motion.preset');
    if (presetSpec && presetSpec.discrete) {
      // The document's `motion.preset` is canonical; a legacy `{ mode }` block (or an
      // older `seqOscParamsView`) maps through the legacy spellings (`spin` = `spin_z`).
      const raw = String(motion.preset || motion.mode || 'off');
      const want = raw === 'spin' ? 'spin_z' : raw;
      const idx = presetSpec.discrete.indexOf(want);
      if (idx >= 0) await setParamSilent('motion.preset', idx);
    }
    state.motionTracks = Array.isArray(motion.tracks)
      ? JSON.parse(JSON.stringify(motion.tracks))
      : [];
    for (const [id, v] of [
      ['motion.period_beats', motion.period_beats],
      ['motion.amp', motion.amp],
      ['motion.phase', motion.phase],
    ]) {
      if (v !== undefined && v !== null && Number.isFinite(Number(v))) await setParamSilent(id, Number(v));
    }
    if (mix) {
      const lawSpec = paramSpecs.get('mix.law');
      const law = String(mix.law || 'smooth');
      if (lawSpec && lawSpec.discrete && lawSpec.discrete.indexOf(law) >= 0) {
        await setParamSilent('mix.law', lawSpec.discrete.indexOf(law));
      }
      for (const [id, v] of [
        ['mix.gain_a', mix.gain_a],
        ['mix.gain_b', mix.gain_b],
        ['mix.xfade', mix.xfade],
      ]) {
        if (v !== undefined && v !== null && Number.isFinite(Number(v))) await setParamSilent(id, Number(v));
      }
    }
  }

  // ───────────────────────────── motion tracks sheet (issue #26) ─────────────────────────────
  // The sheet edits the Rack oscillation's `MotionSpec.tracks` — the `custom` preset's own
  // list. The curve is drawn with the engine's own modulators (ports of
  // `owb_control::modulate::{Keyframes::at, Lfo::at, Envelope::at}` and
  // `owb_project::motion::eval_tracks`), so what the LCD shows is what a frame evaluates.
  // Opened on a preset the list is that preset's read-only bundle
  // (`motion_preset_tracks`); `Copy to custom` materialises it.
  const MOTION_TARGETS = [
    'xform.rz', 'xform.ry', 'xform.rx', 'xform.tx', 'xform.ty', 'xform.tz',
    'xform.sx', 'xform.sy', 'xform.sz', 'xform.sh_xy', 'xform.sh_xz', 'xform.sh_yz',
  ];
  const MOTION_DEG_TARGETS = new Set(['xform.rz', 'xform.ry', 'xform.rx']);
  const MOTION_EASES = ['linear', 'smooth', 'hold'];
  const MOTION_SHAPES = ['sine', 'triangle', 'square', 'saw'];
  const motionUi = {
    open: false, tracks: [], snapshot: [], ix: 0, key: 0,
    locked: false, drag: null, timer: 0,
  };

  function motionClone(v) { return JSON.parse(JSON.stringify(v)); }
  function motionNum(v, fallback = 0) {
    const n = Number(v);
    return Number.isFinite(n) ? n : fallback;
  }
  function motionEsc(s) {
    return String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
  }
  function motionUnit(target) { return MOTION_DEG_TARGETS.has(target) ? '°' : ''; }

  // --- modulator math (ports; keep in step with owb-control / owb-project) ---
  function motionSmooth(u) {
    const x = Math.min(1, Math.max(0, u));
    return x * x * (3 - 2 * x);
  }
  function keyframesAt(points, t) {
    const pts = Array.isArray(points) ? points : [];
    if (!pts.length) return 0;
    if (t <= pts[0].t) return pts[0].value;
    if (t >= pts[pts.length - 1].t) return pts[pts.length - 1].value;
    let i = 1;
    while (i < pts.length && !(pts[i].t > t)) i += 1;
    const a = pts[i - 1];
    const b = pts[i];
    const span = b.t - a.t;
    if (!(span > 0)) return a.value;
    const u = (t - a.t) / span;
    if (a.ease === 'hold' || b.ease === 'hold') return a.value;
    const w = a.ease === 'smooth' || b.ease === 'smooth' ? motionSmooth(u) : u;
    return a.value + (b.value - a.value) * w;
  }
  function lfoAt(lfo, t) {
    const p = motionNum(lfo.rate_hz, 1) * t + motionNum(lfo.phase, 0);
    if (!Number.isFinite(p)) return motionNum(lfo.offset, 0);
    const f = p - Math.floor(p);
    let s;
    switch (lfo.shape) {
      case 'triangle': s = f < 0.25 ? 4 * f : f < 0.75 ? 2 - 4 * f : 4 * f - 4; break;
      case 'square': s = f < 0.5 ? 1 : -1; break;
      case 'saw': s = 2 * f - 1; break;
      default: s = Math.sin(2 * Math.PI * f);
    }
    return motionNum(lfo.offset, 0) + motionNum(lfo.depth, 1) * s;
  }
  function envelopeAt(env, t) {
    const t0 = Number(env.t0);
    if (env.t0 === null || env.t0 === undefined || !Number.isFinite(t0)) return 0;
    const x = t - t0;
    if (!(x > 0)) return 0;
    const attack = Number.isFinite(Number(env.attack_s)) && Number(env.attack_s) > 0
      ? Number(env.attack_s)
      : 0;
    const amount = motionNum(env.amount, 1);
    if (x < attack) return amount * (x / attack);
    const decay = Number(env.decay_s);
    if (!(Number.isFinite(decay) && decay > 0)) return 0;
    return amount * Math.exp(-(x - attack) / decay);
  }
  function motionSourceAt(track, position) {
    const src = (track && track.source) || {};
    if (src.kind === 'keyframes') return keyframesAt(src.points, position);
    if (src.kind === 'lfo') return lfoAt(src, position);
    if (src.kind === 'envelope') return envelopeAt(src, position);
    return 0;
  }
  function motionTrackPeriod(track) {
    const p = Number(track && track.period_beats);
    return Number.isFinite(p) && p > 0 ? p : 1;
  }
  // `eval_tracks`: value = offset + amount * source(local_beat / period_beats + phase).
  function motionTrackValue(track, localBeat) {
    const period = motionTrackPeriod(track);
    const phase = motionNum(track.phase, 0);
    return motionNum(track.offset, 0) + motionNum(track.amount, 0) * motionSourceAt(track, localBeat / period + phase);
  }
  // The Rack's play position in beats: the same arithmetic the backend applies to a frame
  // (`beats_per_frame = (n / 96000) * (bpm / 60)`, bpm 120, n = the scan budget rule).
  function rackBeatsPerFrame() {
    return (sampleBudget() / 96000) * (120 / 60);
  }
  function rackBeatNow() {
    return Math.max(0, motionNum(state.frame, 0)) * rackBeatsPerFrame();
  }

  function motionTrackIndex(target) {
    const i = MOTION_TARGETS.indexOf(target);
    return i >= 0 ? i : 0;
  }
  function motionDefaultKeyframes() {
    return {
      kind: 'keyframes',
      points: [
        { t: 0, value: 0, ease: 'linear' },
        { t: 1, value: 0, ease: 'linear' },
      ],
    };
  }
  function motionNewTrack() {
    const period = Number(state.paramValues['motion.period_beats']);
    return {
      target: 'xform.rz',
      source: motionDefaultKeyframes(),
      amount: 20,
      offset: 0,
      period_beats: Number.isFinite(period) && period > 0 ? period : 2,
      phase: 0,
      mode: 'add',
    };
  }
  // Switch a track's source kind, carrying over what makes sense.
  function motionSetSourceKind(track, kind) {
    const cur = track.source || {};
    if (cur.kind === kind) return;
    if (kind === 'lfo') {
      track.source = { kind: 'lfo', shape: 'sine', rate_hz: 1, depth: 1, offset: 0, phase: 0 };
    } else if (kind === 'keyframes') {
      track.source = motionDefaultKeyframes();
    } else {
      track.source = { kind: 'envelope', attack_s: 0.05, decay_s: 0.4, amount: 1, t0: 0 };
    }
    motionUi.key = 0;
  }

  function motionSheetOpen() {
    const dlg = $('#motionDialog');
    return Boolean(dlg && !dlg.hidden);
  }

  async function openMotionSheet() {
    const dlg = $('#motionDialog');
    if (!dlg) return;
    const preset = oscPresetName();
    motionUi.locked = preset !== 'custom';
    if (motionUi.locked) {
      try {
        motionUi.tracks = await invoke('motion_preset_tracks', {
          preset,
          amp: motionNum(state.paramValues['motion.amp'], 0.1),
          periodBeats: motionNum(state.paramValues['motion.period_beats'], 2),
          phase: motionNum(state.paramValues['motion.phase'], 0),
        });
      } catch (err) {
        motionUi.tracks = [];
        logUi(`motion preset bundle unavailable — ${errText(err)}`);
      }
    } else {
      motionUi.tracks = motionClone(state.motionTracks || []);
    }
    motionUi.snapshot = motionClone(state.motionTracks || []);
    motionUi.ix = 0;
    motionUi.key = 0;
    motionUi.drag = null;
    renderMotionSheet();
    dlg.hidden = false;
    motionUi.open = true;
    trapSheet(dlg);
    startMotionPlayhead();
  }

  function closeMotionSheet() {
    const dlg = $('#motionDialog');
    if (!dlg) return;
    untrapSheet(dlg);
    dlg.hidden = true;
    motionUi.open = false;
    stopMotionPlayhead();
  }

  // The playhead follows the Rack's play position while the sheet is open (driven by a
  // light timer: one `transform` on the playhead line + its chip text).
  function startMotionPlayhead() {
    stopMotionPlayhead();
    motionUi.timer = window.setInterval(updateMotionPlayhead, 120);
  }
  function stopMotionPlayhead() {
    if (motionUi.timer) window.clearInterval(motionUi.timer);
    motionUi.timer = 0;
  }
  function updateMotionPlayhead() {
    if (!motionUi.open) return;
    const track = motionUi.tracks[motionUi.ix];
    const g = $('#mtPlot');
    if (!g || !track) return;
    const t = motionPlayheadT(track);
    const x = MOTION_PLOT.x0 + t * (MOTION_PLOT.x1 - MOTION_PLOT.x0);
    const line = g.querySelector('#mtPlay');
    if (line) {
      line.setAttribute('x1', x.toFixed(1));
      line.setAttribute('x2', x.toFixed(1));
    }
    const chip = g.querySelector('#mtPlayChip');
    if (chip) {
      const txt = `t ${t.toFixed(2)}`;
      if (chip.textContent !== txt) chip.textContent = txt;
    }
  }
  function motionPlayheadT(track) {
    const period = motionTrackPeriod(track);
    const phase = motionNum(track.phase, 0);
    const p = rackBeatNow() / period + phase;
    return p - Math.floor(p);
  }

  // Plot geometry shared by the curve path, the keys and the playhead (viewBox 0 0 480 330).
  const MOTION_PLOT = { x0: 44, x1: 464, y0: 34, y1: 304 };

  function motionCurvePoints(track) {
    const n = 192;
    const pts = [];
    for (let i = 0; i <= n; i += 1) {
      const t = i / n;
      pts.push({ t, v: motionSourceAt(track, t) });
    }
    return pts;
  }

  // The curve LCD: one period of the source, keys as diamonds, the Rack play position.
  function motionCurveSvg(track, selectedKey) {
    const { x0, x1, y0, y1 } = MOTION_PLOT;
    const pts = motionCurvePoints(track);
    let maxAbs = 1;
    for (const p of pts) maxAbs = Math.max(maxAbs, Math.abs(p.v));
    for (const k of (track.source && track.source.points) || []) {
      maxAbs = Math.max(maxAbs, Math.abs(motionNum(k.value, 0)));
    }
    const range = Math.max(1, Math.ceil(maxAbs * 1.1 * 2) / 2);
    const X = (t) => x0 + t * (x1 - x0);
    const Y = (v) => (y0 + y1) / 2 - (Math.max(-range, Math.min(range, v)) / range) * ((y1 - y0) / 2);
    const mid = (y0 + y1) / 2;
    const path = pts
      .map((p, i) => `${i ? 'L' : 'M'}${X(p.t).toFixed(1)} ${Y(p.v).toFixed(2)}`)
      .join(' ');

    const grid = [];
    for (let g = 0; g <= 4; g += 1) {
      const gx = x0 + ((x1 - x0) * g) / 4;
      grid.push(`<line x1="${gx.toFixed(1)}" y1="${y0}" x2="${gx.toFixed(1)}" y2="${y1}" class="mt-grid"/>`);
      const beat = (motionTrackPeriod(track) * g) / 4;
      grid.push(`<text x="${gx.toFixed(1)}" y="${y1 + 16}" class="mt-ax" text-anchor="${g === 0 ? 'start' : g === 4 ? 'end' : 'middle'}">${beat.toFixed(beat % 1 ? 1 : 0)}</text>`);
    }
    grid.push(`<line x1="${x0}" y1="${mid.toFixed(1)}" x2="${x1}" y2="${mid.toFixed(1)}" class="mt-zero"/>`);
    grid.push(`<text x="${x0 - 6}" y="${y0 + 9}" class="mt-ax" text-anchor="end">+${range.toFixed(range % 1 ? 1 : 0)}</text>`);
    grid.push(`<text x="${x0 - 6}" y="${mid + 4}" class="mt-ax" text-anchor="end">0</text>`);
    grid.push(`<text x="${x0 - 6}" y="${y1}" class="mt-ax" text-anchor="end">−${range.toFixed(range % 1 ? 1 : 0)}</text>`);
    grid.push(`<rect x="${x0}" y="${y0}" width="${x1 - x0}" height="${y1 - y0}" class="mt-frame"/>`);
    grid.push(`<text x="${x1}" y="20" class="mt-ax" text-anchor="end">one period · ${motionTrackPeriod(track).toFixed(motionTrackPeriod(track) % 1 ? 1 : 0)} beats</text>`);

    let keys = '';
    const points = (track.source && track.source.points) || [];
    if (track.source && track.source.kind === 'keyframes') {
      keys = points
        .map((k, i) => {
          const cx = X(k.t).toFixed(1);
          const cxIn = Math.min(x1 - 8, Math.max(x0 + 8, Number(cx)));
          const cy = Y(motionNum(k.value, 0)).toFixed(1);
          const sel = i === selectedKey ? ' mt-key--sel' : '';
          return `<path d="M${cxIn.toFixed(1)} ${(Number(cy) - 6).toFixed(1)} L${(cxIn + 6).toFixed(1)} ${cy} L${cxIn.toFixed(1)} ${(Number(cy) + 6).toFixed(1)} L${(cxIn - 6).toFixed(1)} ${cy} Z" class="mt-key${sel}" data-key="${i}"/>`;
        })
        .join('');
    }

    const playT = motionPlayheadT(track);
    const playX = X(playT).toFixed(1);
    const chipX = Math.max(x0 + 2, Math.min(x1 - 56, Number(playX) - 22)).toFixed(1);
    return `<svg id="mtPlot" viewBox="0 0 480 330" role="img" aria-label="track curve over one period">
      ${grid.join('')}
      <line x1="${x0}" y1="${y1}" x2="${x1}" y2="${y1}" class="mt-axis"/>
      <path d="${path}" class="mt-curve"/>
      ${keys}
      <line id="mtPlay" x1="${playX}" y1="${y0}" x2="${playX}" y2="${y1}" class="mt-play"/>
      <rect id="mtPlayChipBg" x="${chipX}" y="${y0 - 16}" width="46" height="15" rx="2" class="mt-chipbg"/>
      <text id="mtPlayChip" x="${(Number(chipX) + 23).toFixed(1)}" y="${y0 - 5}" class="mt-chipt" text-anchor="middle">t ${playT.toFixed(2)}</text>
      <rect id="mtLane" x="${x0}" y="${y0}" width="${x1 - x0}" height="${y1 - y0}" class="mt-lane"/>
    </svg>`;
  }

  function motionRocker(items, active, setName) {
    return `<span class="mt-rocker" data-set="${setName}">${items
      .map((it) => `<b data-v="${motionEsc(it.v)}"${it.v === active ? ' class="on"' : ''}>${motionEsc(it.label)}</b>`)
      .join('')}</span>`;
  }

  // The sheet body: track list (left), editor (centre), track / source / document (right).
  function renderMotionSheet() {
    const dlg = $('#motionDialog');
    if (!dlg) return;
    const preset = oscPresetName();
    const tracks = motionUi.tracks;
    if (motionUi.ix >= tracks.length) motionUi.ix = Math.max(0, tracks.length - 1);
    const track = tracks[motionUi.ix] || null;
    const locked = motionUi.locked;

    setText('#motionPresetWin', locked ? preset.toUpperCase() : 'CUSTOM');
    setText('#motionSub', `${oscLabel()} · oscillation motion`);
    setText('#motionTrackCount', String(tracks.length));
    setText('#motionPresetName', preset);

    // --- left: track list
    const list = $('#motionTrackList');
    if (list) {
      if (!tracks.length) {
        list.innerHTML = `<p class="pl-note mt-empty">${locked
          ? `preset <b>${motionEsc(preset)}</b> expands to no tracks`
          : 'no tracks yet — <b>+ Add track</b> starts one'}</p>`;
      } else {
        list.innerHTML = tracks
          .map((t, i) => {
            const src = t.source || {};
            const meta = src.kind === 'keyframes'
              ? `KEYFRAMES · ${((src.points || []).length)} keys`
              : src.kind === 'lfo'
                ? `LFO ${String(src.shape || '').toUpperCase()}`
                : 'ENVELOPE';
            const amt = `±${motionNum(t.amount, 0).toPrecision(3)}${motionUnit(t.target)}`;
            return `<button type="button" class="mt-trk${i === motionUi.ix ? ' sel' : ''}" data-track="${i}">
              <span class="mt-tk-ix">${String(i + 1).padStart(2, '0')}</span>
              <span class="mt-tk-t">${motionEsc(t.target)}</span>
              <span class="mt-tk-a">${motionEsc(amt)}</span>
              <span class="mt-tk-m">${motionEsc(meta)}</span>
              <span class="mt-tk-p">${motionNum(t.period_beats, 1)} b</span>
            </button>`;
          })
          .join('');
      }
    }
    const copyBtn = $('#motionCopyCustom');
    if (copyBtn) copyBtn.hidden = !locked;

    // --- centre: editor
    const ed = $('#motionEditor');
    if (ed) {
      if (!track) {
        ed.innerHTML = `<section class="pl-panel mt-panel"><header class="pl-ph"><h2><span class="pl-ix">—</span>Editor</h2></header>
          <p class="pl-note">${locked
            ? `The <b>${motionEsc(preset)}</b> preset is a read-only bundle. <b>Copy to custom</b> makes its tracks editable on this oscillation.`
            : 'No track selected — add one on the left.'}</p></section>`;
      } else {
        ed.innerHTML = motionEditorHtml(track, locked);
      }
    }

    // --- right: track / source / document
    const doc = $('#motionDoc');
    if (doc) doc.innerHTML = track ? motionDocHtml(track, locked) : '';

    const revert = $('#motionRevert');
    if (revert) revert.disabled = locked;
    const apply = $('#motionApply');
    if (apply) apply.disabled = locked;
  }

  function oscLabel() {
    if (state.rackOsc && state.rackOsc.name) return state.rackOsc.name;
    const osc = seqCueOsc();
    return (osc && osc.name) || oscStem(state.projectName || 'rack');
  }

  function motionEditorHtml(track, locked) {
    const src = track.source || {};
    const kind = src.kind || 'keyframes';
    const dis = locked ? ' disabled' : '';
    const targetOpts = MOTION_TARGETS
      .map((id) => `<option value="${id}"${id === track.target ? ' selected' : ''}>${id}</option>`)
      .join('');
    const kindRocker = motionRocker([
      { v: 'keyframes', label: 'Keyframes' },
      { v: 'lfo', label: 'LFO' },
      { v: 'envelope', label: 'Envelope' },
    ], kind, 'source');
    const modeRocker = motionRocker([
      { v: 'add', label: 'Add' },
      { v: 'set', label: 'Set' },
    ], track.mode || 'add', 'mode');

    let krow = '';
    let hint = '';
    if (kind === 'keyframes') {
      const pts = src.points || [];
      const k = pts[Math.min(motionUi.key, Math.max(0, pts.length - 1))] || null;
      const kx = pts.length ? Math.min(motionUi.key, pts.length - 1) : 0;
      const values = k
        ? `<span class="mt-ksel">
             <span class="mt-kt">Key ${String(kx + 1).padStart(2, '0')}</span>
             <label><small>beat</small><input type="number" class="mt-num" id="mtKeyBeat" step="0.05" value="${(k.t * motionTrackPeriod(track)).toFixed(2)}"${dis}></label>
             <label><small>value</small><input type="number" class="mt-num" id="mtKeyValue" step="0.01" value="${motionNum(k.value, 0).toFixed(2)}"${dis}></label>
           </span>
           ${motionRocker(MOTION_EASES.map((e) => ({ v: e, label: e[0].toUpperCase() + e.slice(1) })), k.ease || 'linear', 'ease')}`
        : '<span class="mt-ksel"><span class="mt-kt">No keys</span></span>';
      krow = `<div class="mt-krow">${values}<button type="button" class="mt-del" id="mtKeyDel" title="Remove the selected key"${dis}>⌫</button></div>`;
      hint = 'CLICK THE LANE ADDS A KEY · DRAG MOVES BEAT / VALUE · ⌫ REMOVES<br />EASE: HOLD &gt; SMOOTH &gt; LINEAR (EITHER ENDPOINT)';
    } else if (kind === 'lfo') {
      krow = `<div class="mt-krow"><span class="mt-ksel"><span class="mt-kt">Shape</span></span>${motionRocker(
        MOTION_SHAPES.map((s) => ({ v: s, label: s[0].toUpperCase() + s.slice(1) })),
        src.shape || 'sine',
        'shape',
      )}</div>`;
      hint = 'SHAPE ONLY · DEPTH STAYS 1.00 (THE TRACK AMOUNT SCALES IT) · PERIOD AND PHASE LIVE ON THE TRACK';
    } else {
      krow = `<div class="mt-krow"><span class="mt-ksel"><span class="mt-kt">Envelope</span>
        <label><small>t0</small><input type="number" class="mt-num" data-src="t0" step="0.01" value="${src.t0 === null || src.t0 === undefined ? '' : motionNum(src.t0, 0)}"${dis}></label>
        <label><small>attack</small><input type="number" class="mt-num" data-src="attack_s" step="0.01" min="0" value="${motionNum(src.attack_s, 0)}"${dis}></label>
        <label><small>decay</small><input type="number" class="mt-num" data-src="decay_s" step="0.01" min="0" value="${motionNum(src.decay_s, 0)}"${dis}></label>
        <label><small>amount</small><input type="number" class="mt-num" data-src="amount" step="0.05" value="${motionNum(src.amount, 1)}"${dis}></label>
        </span></div>`;
      hint = 'TRIGGERED AT t0 IN SOURCE POSITION (t = local_beat ÷ period_beats + phase) · LINEAR ATTACK · EXPONENTIAL DECAY · NO t0 = SILENT';
    }

    return `<section class="pl-panel mt-panel">
      <header class="pl-ph"><h2><span class="pl-ix">${String(motionUi.ix + 1).padStart(2, '0')}</span>${motionEsc(track.target)}</h2><span class="pl-dom pl-dom--sig">Signal</span></header>
      <div class="mt-bar">
        <label class="mt-fld"><span>Target</span><select id="mtTarget" class="mt-sel"${dis}>${targetOpts}</select></label>
        ${kindRocker}
        ${modeRocker}
      </div>
      <div class="mt-cv">${motionCurveSvg(track, motionUi.key)}</div>
      ${krow}
      <p class="pl-note mt-hint">${hint}</p>
    </section>`;
  }

  function motionDocHtml(track, locked) {
    const src = track.source || {};
    const dis = locked ? ' disabled' : '';
    const unit = motionUnit(track.target);
    const numRow = (id, label, val, step, attr = 'data-trk') =>
      `<label class="mt-spec"><span class="k">${label}</span><span class="v"><input type="number" class="mt-num" ${attr}="${id}" step="${step}" value="${motionNum(val, 0)}"${dis}>${unit && attr === 'data-trk' && id === 'amount' ? `<i>${unit}</i>` : ''}</span></label>`;
    const trackRows = [
      numRow('amount', 'Amount', track.amount, 0.5),
      numRow('period_beats', 'Period', track.period_beats, 0.5),
      numRow('offset', 'Offset', track.offset, 0.05),
      numRow('phase', 'Phase', track.phase, 0.05),
    ].join('');
    let srcRows = '';
    if (src.kind === 'lfo') {
      srcRows = [
        `<label class="mt-spec"><span class="k">Shape</span><span class="v">${motionEsc(src.shape || 'sine')}</span></label>`,
        numRow('depth', 'Depth', src.depth === undefined ? 1 : src.depth, 0.05, 'data-src'),
        numRow('offset', 'LFO offset', src.offset, 0.05, 'data-src'),
        numRow('phase', 'LFO phase', src.phase, 0.05, 'data-src'),
        numRow('rate_hz', 'Rate (of t)', src.rate_hz === undefined ? 1 : src.rate_hz, 0.05, 'data-src'),
      ].join('');
    } else if (src.kind === 'keyframes') {
      const pts = src.points || [];
      const counts = { smooth: 0, linear: 0, hold: 0 };
      for (const k of pts) counts[k.ease || 'linear'] = (counts[k.ease || 'linear'] || 0) + 1;
      srcRows = [
        `<div class="mt-spec"><span class="k">Keys</span><span class="v">${pts.length}</span></div>`,
        `<div class="mt-spec"><span class="k">Ease</span><span class="v">smooth ${counts.smooth} · linear ${counts.linear} · hold ${counts.hold}</span></div>`,
        `<div class="mt-spec"><span class="k">T unit</span><span class="v">cycles (t 0–1)</span></div>`,
      ].join('');
    } else {
      srcRows = [
        `<label class="mt-spec"><span class="k">t0</span><span class="v"><input type="number" class="mt-num" data-src="t0" step="0.01" value="${src.t0 === null || src.t0 === undefined ? '' : motionNum(src.t0, 0)}"${dis}></span></label>`,
        numRow('attack_s', 'Attack', src.attack_s, 0.01, 'data-src'),
        numRow('decay_s', 'Decay', src.decay_s, 0.01, 'data-src'),
        numRow('amount', 'Amount', src.amount === undefined ? 1 : src.amount, 0.05, 'data-src'),
      ].join('');
    }
    const json = JSON.stringify(track, null, 1);
    return `<section class="pl-panel mt-panel">
        <header class="pl-ph"><h2><span class="pl-ix">T</span>Track</h2><span class="mt-cnt">Track ${String(motionUi.ix + 1).padStart(2, '0')}</span></header>
        <div class="mt-specs">${trackRows}</div>
      </section>
      <section class="pl-panel mt-panel">
        <header class="pl-ph"><h2><span class="pl-ix">S</span>Source · ${motionEsc(src.kind || 'keyframes')}</h2></header>
        <div class="mt-specs">${srcRows}</div>
        ${src.kind === 'lfo' ? '<p class="pl-note mt-note">rate_hz 1.000 = one cycle of t, t = local_beat ÷ period_beats + phase</p>' : ''}
      </section>
      <section class="pl-panel mt-panel">
        <header class="pl-ph"><h2><span class="pl-ix">D</span>Document</h2><span class="mt-cnt">.owb → motion</span></header>
        <div class="mt-docpath">PATH · <b>motion.tracks[${motionUi.ix}]</b> · preset ${motionEsc(oscPresetName())}</div>
        <pre class="mt-json">${motionEsc(json)}</pre>
        <p class="pl-note mt-note">WRITTEN AS IS · RE-OPENED IDENTICAL</p>
      </section>`;
  }

  // --- edits (the working copy is `motionUi.tracks`; Apply commits it to the oscillation)
  function motionEdited() {
    renderMotionSheet();
  }

  function motionSelected() {
    const tracks = motionUi.tracks;
    if (!tracks.length || !tracks[motionUi.ix]) return null;
    return tracks[motionUi.ix];
  }

  async function motionCopyToCustom() {
    if (!motionUi.locked) return;
    state.motionTracks = motionClone(motionUi.tracks);
    motionUi.locked = false;
    motionUi.snapshot = motionClone(state.motionTracks);
    const spec = paramSpecs.get('motion.preset');
    if (spec && spec.discrete) {
      const idx = spec.discrete.indexOf('custom');
      if (idx >= 0) await writeParam(spec, idx);
    }
    renderMotionSheet();
  }

  async function applyMotionTracks() {
    if (motionUi.locked) return;
    state.motionTracks = motionClone(motionUi.tracks);
    motionUi.snapshot = motionClone(state.motionTracks);
    const spec = paramSpecs.get('motion.preset');
    if (spec && spec.discrete && oscPresetName() !== 'custom') {
      const idx = spec.discrete.indexOf('custom');
      if (idx >= 0) await writeParam(spec, idx);
    } else {
      markRackChange({ delay: 0 });
    }
    logUi(`motion tracks applied · ${state.motionTracks.length} track${state.motionTracks.length === 1 ? '' : 's'}`);
    renderMotionSheet();
  }

  function revertMotionTracks() {
    if (motionUi.locked) return;
    motionUi.tracks = motionClone(motionUi.snapshot);
    motionUi.ix = Math.min(motionUi.ix, Math.max(0, motionUi.tracks.length - 1));
    motionUi.key = 0;
    renderMotionSheet();
  }

  // --- events (delegated on the dialog: it survives re-rendered innerHTML)
  function wireMotionSheet() {
    const dlg = $('#motionDialog');
    if (!dlg) return;
    $('#motionCloseX').addEventListener('click', closeMotionSheet);
    dlg.addEventListener('click', (e) => {
      if (e.target === dlg) closeMotionSheet();
    });
    $('#motionAddTrack').addEventListener('click', async () => {
      if (motionUi.locked) await motionCopyToCustom();
      motionUi.tracks.push(motionNewTrack());
      motionUi.ix = motionUi.tracks.length - 1;
      motionUi.key = 0;
      motionEdited();
    });
    $('#motionCopyCustom').addEventListener('click', motionCopyToCustom);
    $('#motionRevert').addEventListener('click', revertMotionTracks);
    $('#motionApply').addEventListener('click', applyMotionTracks);
    const openBtn = $('#rackMotionTracks');
    if (openBtn) openBtn.addEventListener('click', () => { openMotionSheet(); });

    // list selection
    $('#motionTrackList').addEventListener('click', (e) => {
      const row = e.target.closest('[data-track]');
      if (!row) return;
      motionUi.ix = Number(row.dataset.track) || 0;
      motionUi.key = 0;
      motionEdited();
    });

    // editor controls (delegated)
    $('#motionEditor').addEventListener('click', (e) => {
      const track = motionSelected();
      if (!track) return;
      const rock = e.target.closest('.mt-rocker b');
      if (rock) {
        if (motionUi.locked) return;
        const set = rock.parentElement.dataset.set;
        const v = rock.dataset.v;
        if (set === 'source') motionSetSourceKind(track, v);
        else if (set === 'mode') track.mode = v;
        else if (set === 'shape' && track.source) track.source.shape = v;
        else if (set === 'ease' && track.source && track.source.points) {
          const k = track.source.points[Math.min(motionUi.key, track.source.points.length - 1)];
          if (k) k.ease = v;
        }
        motionEdited();
        return;
      }
      if (e.target.closest('#mtKeyDel')) {
        if (motionUi.locked) return;
        const pts = track.source && track.source.points;
        if (!pts || pts.length <= 2) return;
        pts.splice(Math.min(motionUi.key, pts.length - 1), 1);
        motionUi.key = Math.max(0, Math.min(motionUi.key, pts.length - 1));
        motionEdited();
        return;
      }
      const key = e.target.closest('.mt-key');
      if (key) {
        motionUi.key = Number(key.dataset.key) || 0;
        motionEdited();
      }
    });
    $('#motionEditor').addEventListener('change', (e) => {
      const track = motionSelected();
      if (!track) return;
      const t = e.target;
      if (t.id === 'mtTarget') { track.target = t.value; motionEdited(); return; }
      if (t.id === 'mtKeyBeat' && track.source && track.source.points) {
        const k = track.source.points[Math.min(motionUi.key, track.source.points.length - 1)];
        if (k) k.t = Math.max(0, Math.min(1, motionNum(t.value, 0) / motionTrackPeriod(track)));
        motionEdited();
        return;
      }
      if (t.id === 'mtKeyValue' && track.source && track.source.points) {
        const k = track.source.points[Math.min(motionUi.key, track.source.points.length - 1)];
        if (k) k.value = motionNum(t.value, 0);
        motionEdited();
        return;
      }
      if (t.dataset && t.dataset.src && track.source) {
        const v = t.value === '' ? null : motionNum(t.value, 0);
        if (t.dataset.src === 't0') track.source.t0 = v;
        else track.source[t.dataset.src] = v === null ? 0 : v;
        motionEdited();
      }
    });

    // right column numeric edits (delegated)
    $('#motionDoc').addEventListener('change', (e) => {
      const track = motionSelected();
      if (!track || motionUi.locked) return;
      const t = e.target;
      if (t.dataset && t.dataset.trk) {
        track[t.dataset.trk] = motionNum(t.value, 0);
        motionEdited();
      } else if (t.dataset && t.dataset.src && track.source) {
        if (t.dataset.src === 't0') track.source.t0 = t.value === '' ? null : motionNum(t.value, 0);
        else track.source[t.dataset.src] = motionNum(t.value, 0);
        motionEdited();
      }
    });

    // curve lane: click adds a key and drags it; existing keys drag; pointer events keep
    // working when the pointer leaves the svg (pointer capture).
    const plotToTv = (svg, ev) => {
      const r = svg.getBoundingClientRect();
      const x = ((ev.clientX - r.left) / r.width) * 480;
      const y = ((ev.clientY - r.top) / r.height) * 330;
      const { x0, x1, y0, y1 } = MOTION_PLOT;
      const t = Math.max(0, Math.min(1, (x - x0) / (x1 - x0)));
      const track = motionSelected();
      let maxAbs = 1;
      for (const p of motionCurvePoints(track)) maxAbs = Math.max(maxAbs, Math.abs(p.v));
      for (const k of (track.source && track.source.points) || []) maxAbs = Math.max(maxAbs, Math.abs(motionNum(k.value, 0)));
      const range = Math.max(1, Math.ceil(maxAbs * 1.1 * 2) / 2);
      const mid = (y0 + y1) / 2;
      const v = Math.max(-range, Math.min(range, ((mid - y) / ((y1 - y0) / 2)) * range));
      return { t, v };
    };
    const onMove = (ev) => {
      const drag = motionUi.drag;
      if (!drag) return;
      const track = motionSelected();
      if (!track || !track.source || !track.source.points) return;
      const pts = track.source.points;
      const k = pts[drag.i];
      if (!k) return;
      const { t, v } = plotToTv(drag.svg, ev);
      k.t = Math.round(t * 100) / 100;
      k.value = Math.round(v * 100) / 100;
      sortMotionKeys(pts);
      drag.i = pts.indexOf(k);
      motionUi.key = drag.i;
      renderMotionSheet();
      // keep capture on the fresh svg after re-render
      const fresh = $('#mtPlot');
      if (fresh) {
        motionUi.drag = { ...drag, svg: fresh };
        try { fresh.setPointerCapture(ev.pointerId); } catch (_) { /* not captured */ }
      }
    };
    const onUp = () => {
      if (!motionUi.drag) return;
      motionUi.drag = null;
      motionEdited();
    };
    dlg.addEventListener('pointerdown', (e) => {
      if (motionUi.locked) return;
      const track = motionSelected();
      if (!track || !track.source || track.source.kind !== 'keyframes') return;
      if (!e.target.closest('#mtPlot') && !e.target.closest('#mtLane') && !e.target.closest('.mt-key')) return;
      const svg = e.target.closest('svg');
      if (!svg) return;
      const pts = track.source.points || (track.source.points = []);
      const keyEl = e.target.closest('.mt-key');
      if (keyEl) {
        motionUi.key = Number(keyEl.dataset.key) || 0;
        motionUi.drag = { i: motionUi.key, svg };
      } else {
        const { t, v } = plotToTv(svg, e);
        const k = { t: Math.round(t * 100) / 100, value: Math.round(v * 100) / 100, ease: 'linear' };
        pts.push(k);
        sortMotionKeys(pts);
        motionUi.key = pts.indexOf(k);
        motionUi.drag = { i: motionUi.key, svg };
      }
      try { svg.setPointerCapture(e.pointerId); } catch (_) { /* not captured */ }
      motionEdited();
    });
    dlg.addEventListener('pointermove', onMove);
    dlg.addEventListener('pointerup', onUp);
    dlg.addEventListener('pointercancel', onUp);
  }

  // Keyframes are sorted by `t` (the modulator's contract: the engine clamps and
  // interpolates over the sorted list).
  function sortMotionKeys(pts) {
    pts.sort((a, b) => motionNum(a.t, 0) - motionNum(b.t, 0));
  }

  // ── SEQ ↔ Rack: the selected cue's oscillation is the Rack's instrument ──
  // The cue field selects an oscillation (`resolvedOscillation`): entering the Rack loads
  // it there — its source, every registry value its graph carries (`graph_read_params`),
  // its profile/look/motion/mix/CC bindings — and Rack edits are written back into it when
  // SEQ is entered again: the bound graph is patched in place (`graph_patch_params`, only
  // the slots the Rack controls) so nodes the Rack's chain does not build survive.
  // `state.rackOsc` is that binding: `{ name, dirty, graphJson }`, `null` when the Rack is
  // not editing a project oscillation.
  function seqCueOsc() {
    const doc = wbp().doc;
    if (!doc || !doc.cues || !doc.cues.length) return null;
    const i = Math.max(0, Math.min(doc.cues.length - 1, Number(wbp().cue) || 0));
    const cue = doc.cues[i];
    if (!cue) return null;
    const name = cue.resolvedOscillation || cue.oscillation || '';
    if (!name) return null;
    return (doc.oscillations || []).find((o) => o.name === name) || null;
  }

  // The ProjectDoc oscillation summary in the shape `applyOscParams` reads (the `.osc`
  // document shape: `{ profile, look{exposure,bloom,halo,slow_frac}, motion{preset,…} }`).
  function seqOscParamsView(osc) {
    return {
      profile: osc.profile,
      look: {
        exposure: osc.exposure,
        bloom: osc.bloom,
        halo: osc.halo,
        slow_frac: osc.slowFrac,
      },
      motion: {
        preset: osc.motion,
        period_beats: osc.motionPeriodBeats,
        amp: osc.motionAmp,
        phase: osc.motionPhase,
        tracks: osc.motionTracks || [],
      },
    };
  }

  // Adopt the SEQ-selected oscillation as the Rack's instrument. Returns true when the
  // Rack was rebound (a no-op when it is already bound to the same oscillation).
  async function bindRackToSeqOsc() {
    const doc = wbp().doc;
    const osc = seqCueOsc();
    if (!doc || !osc) {
      state.rackOsc = null;
      clearRackOrigin();
      return false;
    }
    if (state.rackOsc && state.rackOsc.name === osc.name) return false;
    let graph = null;
    try {
      graph = JSON.parse(osc.graphJson || 'null');
    } catch (err) {
      graph = null;
    }
    if (!graph || !Array.isArray(graph.nodes) || !Array.isArray(graph.edges)) {
      showError(`Oscillation "${osc.name}" has an unreadable graph`);
      state.rackOsc = null;
      clearRackOrigin();
      return false;
    }
    // Every registry value the graph carries + its source node (the inverse of the
    // Rack's own `rack_graph`). A failed read still loads the oscillation's fields.
    let seed = null;
    try {
      seed = await invoke('graph_read_params', { graph: osc.graphJson });
    } catch (err) {
      console.warn('graph_read_params', err);
    }
    stopRackTransportForLoad();
    if (seed && seed.source && seed.source.mode) {
      if (seed.source.mode === 'file' && seed.source.text) {
        setFileInfo(seed.source.text);
        state.sourceMode = 'file';
      } else {
        state.sourceMode = 'text';
        state.text = seed.source.text || '';
      }
    }
    syncSourceUi();
    if (seed && seed.values) {
      for (const [id, value] of Object.entries(seed.values)) {
        await setParamSilent(id, value);
      }
    }
    await applyOscParams(seqOscParamsView(osc), osc.mix || null);
    const mix = osc.mix || null;
    state.mix = {
      source: mix && (mix.source === 'file' || mix.source === 'stream') ? mix.source : 'none',
      path: mix && mix.path ? oscResolveBed(mix.path, doc.path || '') : '',
      device: (mix && mix.device) || '',
      mute: Boolean(mix && mix.mute),
    };
    state.ccBindings = normalizeCcBindings(osc.ccBindings || []);
    state.tapModulators = normalizeTapModulators(osc.tap_modulators || osc.tapModulators || []);
    ccUi.echo = {};
    syncCcMarks();
    renderCcBindings();
    syncBackendCcBindings();
    // The Rack's own graph is the param-built instrument, not a frozen custom graph: every
    // knob keeps editing it (the oscillation's graph is reproduced by `rack_graph`).
    state.customGraph = null;
    state.rackError = null;
    state.frame = 0;
    state.rackDirty = true;
    state.projectName = `${osc.name}.osc`;
    state.projectPath = '';
    // Keep the bound graph document: the write-back patches it in place (`flushRackOscToSeq`).
    state.rackOsc = { name: osc.name, dirty: false, graphJson: osc.graphJson };
    // The look's slow tail is not a registry param and `mix` is optional: keep both from the
    // document so the write-back neither rewrites the tail nor materialises a mixer block.
    noteRackOrigin(osc.slowTauMs, osc.mix);
    setProjectMode();
    syncMixUi();
    updateTransport();
    hideError();
    logUi(`Rack ← ${osc.name}`);
    await refreshParamValuesFromBackend();
    syncMixUi();
    return true;
  }

  // Write the Rack's edits back into the bound oscillation (entering SEQ): one validated
  // `oscSet` batch under the oscillation's own name, keeping the parts the Rack does not
  // model (`camera`, `morph`, `notes`).
  //
  // The graph is the bound graph patched in place (`graph_patch_params`): the Rack's source,
  // `warp.kind` and every registry value whose slot the graph carries are rewritten and the
  // nodes its chain does not build (`hatch`, `resample`, `select-group`, `morph`) keep their
  // slots and edges. `buildOscillation`'s fresh Rack graph is the fallback, used only when
  // there is no bound graph to patch.
  async function flushRackOscToSeq() {
    const bound = state.rackOsc;
    const doc = wbp().doc;
    if (!bound || !bound.dirty || !doc) return false;
    const oscInfo = (doc.oscillations || []).find((o) => o.name === bound.name);
    if (!oscInfo || !doc.cues || !doc.cues.length) return false;
    let osc;
    try {
      osc = await buildOscillation(doc.path || '');
      if (bound.graphJson) {
        try {
          const patched = await invoke('graph_patch_params', {
            graph: bound.graphJson,
            source: rackGraphRequest().source,
            values: { ...state.paramValues },
          });
          osc.graph = JSON.parse(patched);
        } catch (err) {
          console.warn('graph_patch_params', err);
        }
      }
    } catch (err) {
      wbShowError(errText(err));
      return false;
    }
    osc.name = bound.name;
    if (oscInfo.camera != null) osc.camera = oscInfo.camera;
    if (oscInfo.morph != null) osc.morph = oscInfo.morph;
    if (oscInfo.notes != null) osc.notes = oscInfo.notes;
    bound.dirty = false;
    queueSeqEdit('osc:sync', () => [{ op: 'oscSet', oscillation: osc }], { cueIndex: wbp().cue });
    await waitSeqEdits();
    return true;
  }

  async function openOsc(path) {
    if (state.workbench && !confirmDiscard()) return;
    if (state.workbench) discardSeqDoc();
    stopRackTransportForLoad();
    // A picked `.osc` is the Rack's own document, not an edit of a project oscillation.
    state.rackOsc = null;
    const res = await invoke('osc_open', { path });
    const osc = (res && res.oscillation) || {};
    const mix = (res && res.mix) || osc.mix || null;
    const graph = (res && res.graph) || osc.graph;
    if (!graph || !Array.isArray(graph.nodes) || !Array.isArray(graph.edges)) {
      showError('Oscillation graph invalid: missing nodes/edges arrays');
      clearRackOrigin();
      return;
    }
    state.mix = {
      source: mix && (mix.source === 'file' || mix.source === 'stream') ? mix.source : 'none',
      path: mix && mix.path ? oscResolveBed(mix.path, path) : '',
      device: (mix && mix.device) || '',
      mute: Boolean(mix && mix.mute),
    };
    // The document's CC bindings ride in `Oscillation.cc_bindings`: load them into the
    // state, the knob sub-marks and the backend CC runtime.
    state.ccBindings = normalizeCcBindings(osc.cc_bindings || osc.ccBindings || []);
    // The Rack document's audio-tap modulators (`Oscillation.tap_modulators`) ride
    // straight into `rack_graph` requests / the play thread.
    state.tapModulators = normalizeTapModulators(osc.tap_modulators || osc.tapModulators || []);
    ccUi.echo = {};
    syncCcMarks();
    renderCcBindings();
    syncBackendCcBindings();
    await applyOscParams(osc, mix);
    // SAVE on the Rack rewrites this document through `buildOscillation`: keep the slow tail,
    // the presence of the mixer block and the mixer state it was loaded with.
    noteRackOrigin(osc.look && osc.look.slow_tau_ms, mix);
    state.customGraph = graph;
    state.rackError = null;
    state.projectPath = path;
    state.projectName = path.split(/[\\/]/).pop() || 'project.osc';
    state.frame = 0;
    syncMixUi();
    if (state.workbench) {
      await setWorkbench(false);
      await waitForRackIdle();
      logUi(`Loaded ${state.projectName}`);
      await refreshParamValuesFromBackend();
      syncMixUi();
      return;
    }
    setProjectMode();
    updateTransport();
    hideError();
    logUi(`Loaded ${state.projectName}`);
    await renderRackToStore();
    await refreshParamValuesFromBackend();
    syncMixUi();
  }

  async function openProject() {
    let pickedExt = '';
    try {
      // Rack Open: `.osc` oscillation documents, bare graph JSON and `.owb` projects.
      // The graph filter offers osc/json/owbproj; a picked `.owb` still routes to the
      // Show loader instead of being parsed as graph JSON (C10/R3).
      const path = await invoke('pick_file', { kind: 'graph' });
      if (!path) return;
      pickedExt = sourceExt(path);
      if (pickedExt === 'owb') {
        const loaded = await wbLoad(path);
        if (loaded && !state.workbench) setWorkbench(true);
        return;
      }
      if (pickedExt === 'osc') {
        await openOsc(path);
        return;
      }
      if (state.workbench && !confirmDiscard()) return;
      if (state.workbench) discardSeqDoc();
      stopRackTransportForLoad();
      // A picked graph JSON is the Rack's own document, not an edit of a project oscillation.
      state.rackOsc = null;
      const text = await invoke('load_project', { path });
      let parsed;
      try {
        parsed = JSON.parse(text);
      } catch (e) {
        showError(`Project JSON invalid: ${e.message}`);
        return;
      }
      if (!parsed || !Array.isArray(parsed.nodes) || !Array.isArray(parsed.edges)) {
        showError('Project JSON invalid: missing nodes/edges arrays');
        return;
      }
      state.customGraph = parsed;
      state.rackError = null;
      state.projectPath = path;
      state.projectName = path.split(/[\\/]/).pop() || 'project.owbproj';
      state.frame = 0;
      // A bare graph has no `Oscillation` behind it: SAVE falls back to `OscLook` defaults.
      clearRackOrigin();
      if (state.workbench) {
        await setWorkbench(false);
        await waitForRackIdle();
        logUi(`Loaded ${state.projectName}`);
        await refreshParamValuesFromBackend();
        return;
      }
      setProjectMode();
      updateTransport();
      hideError();
      logUi(`Loaded ${state.projectName}`);
      await renderRackToStore();
      await refreshParamValuesFromBackend();
    } catch (err) {
      showError((err && err.message) || String(err), pickedExt === 'osc' ? 'G' : undefined);
    }
  }

  async function saveProject() {
    if (state.workbench) return wbSave();
    let ext = '';
    try {
      const path = await invoke('pick_save_path', {
        defaultName: oscSaveDefaultName(),
        extension: 'osc',
      });
      if (!path) return;
      ext = sourceExt(path);
      if (ext === 'owb') {
        showError('Refusing to save graph JSON over an .owb — use SEQ → Save for a project');
        return;
      }
      if (ext === 'osc') {
        const oscillation = await buildOscillation(path);
        await invoke('osc_save', { path, oscillation });
        state.projectPath = path;
        state.projectName = path.split(/[\\/]/).pop() || state.projectName;
        setProjectMode();
        logUi(`Saved ${state.projectName}`);
        return;
      }
      // Any other extension (`.json`, `.owbproj`) still writes the bare graph JSON.
      await refreshRackGraph();
      const graph = graphString();
      await invoke('save_project', { path, graph });
      state.projectPath = path;
      state.projectName = path.split(/[\\/]/).pop() || state.projectName;
      setProjectMode();
      logUi(`Saved ${state.projectName}`);
    } catch (err) {
      showError((err && err.message) || String(err), ext === 'osc' ? 'G' : undefined);
    }
  }

  async function exportPng() {
    const showSurface = state.workbench || (state.stage.active && state.stage.prev === 'show');
    let frame;
    let defaultName;
    if (showSurface) {
      // SEQ/Stage (C3): `project_frame_raw` records each project frame in the export
      // slots, keyed by the scanner's `frameIndex` (the same number the meta carries).
      const meta = wbp().meta;
      if (!meta || !Number.isFinite(Number(meta.frameIndex))) {
        showError('Nothing rendered yet — no project frame to export');
        return;
      }
      frame = Number(meta.frameIndex);
      const profile = meta.profile || state.preview.profile;
      defaultName = `owb_${profile}_f${String(frame).padStart(3, '0')}.png`;
    } else {
      if (!state.lastResp) {
        showError('Nothing rendered yet — no frame to export');
        return;
      }
      frame = state.frame;
      defaultName = `owb_${state.preview.profile}_f${String(state.frame).padStart(3, '0')}.png`;
    }
    try {
      const path = await invoke('pick_save_path', { defaultName, extension: 'png' });
      if (!path) return;
      // A fast-seeked Rack frame is not the exact replay: run one fastSeek = false
      // render and wait for it before the export reads the engine's frame.
      if (!showSurface) await ensureExactReplay();
      // Issue #72/#103: name the frame the user is looking at. The export job runs at the
      // head of the worker queue, so a playback or coalesced-edit render may already have
      // moved the engine on; the backend then refuses the stale export instead of writing a
      // picture that was never on screen. `state.frame` is the frame the requests (and the
      // file name above) are built from.
      await invoke('save_rendered_png', { path, frame });
      logUi(`Exported ${path.split(/[\\/]/).pop()}`);
    } catch (err) {
      showError((err && err.message) || String(err));
    }
  }

  async function applyJson() {
    if (state.workbench && !confirmDiscard()) return;
    const el = $('#projectJson');
    let parsed;
    try {
      parsed = JSON.parse(el.value);
    } catch (e) {
      showError(`Project JSON invalid: ${e.message}`);
      return;
    }
    if (!parsed || !Array.isArray(parsed.nodes) || !Array.isArray(parsed.edges)) {
      showError('Project JSON invalid: missing nodes/edges arrays');
      return;
    }
    state.customGraph = parsed;
    // A pasted graph is a bare document, not an `Oscillation`: SAVE writes the look defaults.
    clearRackOrigin();
    setProjectMode();
    hideError();
    clearExactTimer();
    editState.fastSeekWanted = false;
    editState.fastSeekShown = false;
    editState.exactPending = true;
    editState.exactSentAt = 0;
    updateRackSeekTag();
    logUi('Custom graph applied');
    await renderRackToStore();
    await refreshParamValuesFromBackend();
  }

  // ═══════════════════════ project workbench (#30) ═══════════════════════
  // A second screen over an opened `.owb`: cue table, beat scrub + internal-clock
  // transport, selected-cue inspector, trigger-map editor. Every frame comes from
  // `project_render`, which is the same binary payload as `render_raw` (#29), so the
  // pixels travel as RGB8 into the same cached ImageData path — one composite, two
  // screens.
  const wbp = () => state.project;
  const errText = (err) => (err && err.message) || String(err);

  // SEQ feedback rides the SEQ status strip; failures also go to the shared error
  // banner and the Stage badge (C9).
  function wbMsg(msg) {
    logUi(msg);
    // Success/status feedback flashes on the SEQ status strip, then returns to the
    // canonical READY line (refreshed on a timer, see `seqFlash`).
    if (state.workbench) seqFlash(String(msg));
  }

  function wbShowError(msg) {
    logUi(msg);
    showError(msg);
    showStageError(msg);
    if (wbp().statusFlashTimer) {
      clearTimeout(wbp().statusFlashTimer);
      wbp().statusFlashTimer = 0;
    }
    wbp().statusFlash = '';
    if (state.workbench && seqUi.status) seqUi.status.setMessage(`ERROR · ${msg}`);
  }

  // J5: unsaved Show edits. `window.confirm` may be absent in a test mock; treat that
  // as "proceed" so clean/dirty flows do not throw.
  function confirmDiscard() {
    if (!wbp().dirty) return true;
    if (typeof window === 'undefined' || typeof window.confirm !== 'function') return true;
    return window.confirm('Discard unsaved changes?');
  }

  // Accepted discard: forget the dirty SEQ document before another file loads (B27) —
  // loading a .osc / graph JSON from SEQ used to leave the old dirty doc reachable.
  function discardSeqDoc() {
    const p = wbp();
    p.doc = null;
    p.dirty = false;
    p.bpm = 120;
    p.looping = false;
    p.triggers = [];
    p.triggersKey = '';
    p.cueLengthBeats = [];
    p.cue = 0;
    p.page = 0;
    p.selCue = -1;
    p.metaCue = -1;
    p.sceneUiCue = -1;
    p.beat = 0;
    p.sceneOverrides = {};
    p.live = null;
    if (p.statusFlashTimer) { clearTimeout(p.statusFlashTimer); p.statusFlashTimer = 0; }
    p.statusFlash = '';
  }

  // Loading another document stops the audible Rack thread (B09): it used to keep
  // playing behind the newly opened file / graph.
  function stopRackTransportForLoad() {
    if (state.playing) stopPlay(false);
    stopRackPlayAudio();
  }

  function wbMarkDirty() {
    wbp().dirty = true;
    updateRackContext();
    refreshSeqStatus();
  }

  /// The cue covering `beat` — the same rule as `Project::locate` (wrap when looping,
  /// hold the last cue otherwise).
  function wbCueFor(beat) {
    const doc = wbp().doc;
    if (!doc || !doc.cues.length) return null;
    const total = doc.totalBeats || 0;
    let b = Number(beat);
    if (!Number.isFinite(b)) b = 0;
    if (doc.looping && total > 0) b = ((b % total) + total) % total;
    for (const cue of doc.cues) {
      if (b < cue.startBeat + cue.lengthBeats) return cue;
    }
    return doc.cues[doc.cues.length - 1];
  }

  function setWorkbench(on) {
    state.workbench = Boolean(on);
    const appEl = $('#app');
    if (appEl) {
      appEl.classList.toggle('project-view', state.workbench);
      appEl.classList.toggle('rack-view', !state.workbench);
    }
    const rackSurface = $('#rackSurface');
    if (rackSurface) rackSurface.hidden = state.workbench;
    const seqSurface = $('#seqSurface');
    if (seqSurface) seqSurface.hidden = !state.workbench;
    if (rackUi.rocker) rackUi.rocker.setValue(state.workbench ? 'SEQ' : 'RACK');
    if (seqUi.rocker) seqUi.rocker.setValue(state.workbench ? 'SEQ' : 'RACK');
    updateRackContext();
    if (state.workbench) {
      // Do not keep the editor's playback loop rendering behind the workbench.
      if (state.playing) stopPlay(false);
      if (liveActive()) wbLiveStop(false);
      const showDeck = () => {
        if (wbp().doc) {
          updateSeqDoc();
          renderProjectFrame(true);
        } else {
          // No document yet: show the empty deck, stop the Rack preview thread, and open
          // the default untitled draft (`project_new`) so the cue field is live.
          updateSeqDoc();
          stopPreview();
          ensureWbDraft();
        }
      };
      // Rack edits for the bound oscillation are written back into the document first,
      // so the deck (and its frame) shows them.
      if (state.rackOsc && state.rackOsc.dirty) {
        return flushRackOscToSeq().then(showDeck);
      }
      showDeck();
    } else {
      if (wbp().playing) wbStop(false);
      if (liveActive()) wbLiveStop(false);
      clearExactTimer();
      editState.fastSeekWanted = false;
      editState.exactPending = true;
      editState.exactSentAt = 0;
      editState.fastSeekShown = false;
      updateRackSeekTag();
      setProjectMode();
      // The SEQ-selected oscillation becomes the Rack's instrument (source + every
      // registry value its graph carries + profile/look/motion/mix/CC); render after it
      // loads.
      return bindRackToSeqOsc().then(() => renderNow());
    }
  }

  // ── frames ────────────────────────────────────────────────────────────
  // Rack / Show raster and playback rate come from the registry params
  // `render.raster` / `render.preview_fps` (mirrored in `state.preview`) instead of
  // per-surface constants (C5 / J11).
  function projectRequest(reset) {
    const live = Boolean(wbp().live && wbp().live.running);
    const raster = Math.max(1, Math.round(Number(state.preview.res) || 512));
    const req = {
      beat: wbp().beat,
      resolution: raster,
      previewResolution: wbp().playing || live ? Math.min(raster, 256) : null,
      reset: Boolean(reset),
    };
    // While a live run is active the pane draws the show's published post-mix block
    // (`PreviewRequest.liveFrames`, issue #36): the request carries no music bed, because
    // the live thread already evaluated the document and summed the bed — the preview
    // never re-derives a slice of it. The snapshot's `beat` only seeds a paused frame.
    // Screen-class scene look overrides ride the existing `project_render`
    // override fields for a cue with no scene (a scene's look is in the document and
    // the frame renderer resolves it through `Project::appearance_at`).
    const cue = wbCueFor(wbp().beat);
    const ov = cue && !cue.scene ? wbp().sceneOverrides[cue.index] : null;
    if (ov) {
      for (const key of ['exposure', 'bloom', 'halo', 'persistence']) {
        if (Number.isFinite(Number(ov[key]))) req[key] = Number(ov[key]);
      }
    }
    return req;
  }

  async function renderProjectFrame(reset = false) {
    if (!wbp().doc || !wbp().doc.cues.length) return; // no cue: nothing to render
    if (!(state.workbench || state.stage.active)) return;
    if (activeSurface() !== 'project') return;
    // Same push transport as the Rack: a snapshot update (coalesced to one animation
    // frame) or, for the first frame / a surface switch, `preview_start`. Playback
    // advances the beat in the preview thread; paused frames render on demand.
    const snap = buildPreviewSnapshot('project', Boolean(reset));
    if (pv.active && pv.surface === 'project' && pv.channel) {
      queuePreviewUpdate(snap);
    } else {
      await startPreview('project', snap);
    }
  }

  // A BPM/LOOP edit changes no frame, so nothing re-renders: refresh the transport
  // readout in place, keeping the transition word of the last frame (#99).
  // ── internal-clock transport ──────────────────────────────────────────
  // Playback advances in the preview thread (one deadline grid on the Rust side, see
  // preview.rs); the front end only owns pause/seek/stop and the readouts.
  function wbStart() {
    if (!wbp().doc || !wbp().doc.cues.length || wbp().playing) return;
    if (liveActive()) {
      wbMsg('a live run owns the transport: Stop it first');
      return;
    }
    wbp().playing = true;
    wbp().tickAt = performance.now();
    updateWbTransport();
    renderProjectFrame(false);
  }

  function wbStop(rerender = true) {
    if (!wbp().playing) return;
    wbp().playing = false;
    if (wbp().timer) {
      clearTimeout(wbp().timer);
      wbp().timer = null;
    }
    updateWbTransport();
    // Paused frames are the single-exposure parity render (`reset`): the same pixels
    // `owb project render --out` writes at this beat.
    if (rerender) renderProjectFrame(true);
    else pushPlayingState('project');
    scheduleSeqThumbs(0);
  }

  function wbTogglePlay() {
    if (liveActive()) {
      // Space stops the live run: it, not this screen, is the transport then.
      wbLiveStop(true);
      return;
    }
    if (wbp().playing) wbStop();
    else wbStart();
  }

  function setProjectBeatUi() {
    const doc = wbp().doc;
    const total = doc ? Number(doc.totalBeats) || 0 : 0;
    const beat = Number(wbp().beat) || 0;
    const slider = $('#wbBeat');
    if (slider) {
      const maxV = String(total);
      if (slider.max !== maxV) slider.max = maxV;
      if (document.activeElement !== slider && Number(slider.value) !== beat) {
        slider.value = String(beat);
      }
    }
    const cue = wbCueFor(beat);
    if (doc) updateSeqBeatUi(doc, beat, total, cue);
    else {
      setText('#wbBeatRead', 'BEAT 0.00 / 0.00');
      setText('#wbCueRead', 'CUE —');
    }
    // Selection follows the playhead (click selects + seeks; a scrub or playback moves
    // the selection to the cue under the carriage).
    if (cue && wbp().selCue !== cue.index) {
      updateSeqSelection(cue.index);
    }
    updateWbTransport();
    updateStageHud();
  }

  function updateWbTransport() {
    const play = $('#wbPlay');
    if (!play) return;
    const playing = wbp().playing;
    $('#wbIconPlay').hidden = playing;
    $('#wbIconPause').hidden = !playing;
    play.classList.toggle('playing', playing);
  }

  // ── live playback (#31): device sink, MIDI clock, OSC session ─────────
  // The backend owns the live transport (`live_start` / `live_stop` /
  // `live_status`): a thread steps `owb_project::Session`, writes its frames to
  // the cpal sink (or drops them in dry mode) and publishes a snapshot. This
  // screen polls that snapshot and draws the reported beat through
  // `project_render`, so the picture follows the same beat the device is playing.
  function liveActive() {
    return Boolean(wbp().live && wbp().live.running);
  }

  function liveControlsDisabled(disabled) {
    // #wbBpm too (#109): Go live reads the tempo once at start; editing it during a run
    // changed the field but not the transport (readout stayed on the old bpm).
    for (const sel of ['#wbClock', '#wbMidiPort', '#wbOscPort', '#wbQuantise', '#wbDevice', '#wbDry', '#wbRefreshPorts', '#wbRewind', '#wbPrev', '#wbNext', '#wbPlay', '#wbBeat', '#wbMusic', '#wbMixShape', '#wbMixMusic']) {
      const el = $(sel);
      if (el) el.disabled = disabled;
    }
    if (seqUi.bpmKnob) seqUi.bpmKnob.setDisabled(disabled || !wbp().doc);
    if (seqUi.loopKey) seqUi.loopKey.setDisabled(disabled || !wbp().doc);
    if (seqUi.quantKey) seqUi.quantKey.setDisabled(disabled || !wbp().doc);
    // Cue-field writes are refused while a live run owns the transport.
    const doc = wbp().doc;
    const hasCue = Boolean(doc && doc.cues.length);
    seqSetCueControlsDisabled(disabled || !doc, {
      hasCue: !disabled && hasCue,
      canAdd: !disabled && Boolean(doc && (hasCue || doc.oscillations.length)),
    });
    const start = $('#wbLiveStart');
    const stop = $('#wbLiveStop');
    if (start) start.disabled = disabled || !wbp().doc;
    if (stop) stop.disabled = !disabled;
  }

  function updateWbLiveUi() {
    const status = wbp().live;
    const running = Boolean(status && status.running);
    // The jack bay's armed look and click role depend on both ARM and a live run
    // (#69): a run starting/stopping changes what the scene jacks are, so re-render
    // the bay on that transition only — this runs at the 15 Hz poll, and a rebuild
    // each tick would drop focus and flicker the jacks.
    if (wbp().bayLive !== running) {
      wbp().bayLive = running;
      renderSeqJackBay();
    }
    const line = $('#wbLiveState');
    if (line) {
      if (running) {
        const clock = String(status.clock || 'internal');
        const clockName = clock === 'midi' ? 'MIDI' : clock;
        const q = String(status.quantise || 'now');
        const cueN = (Number(status.cueIndex) || 0) + 1;
        const beatN = Number(status.beat || 0).toFixed(2);
        line.textContent = `● LIVE (${clockName}, quantise ${q}) · cue ${cueN} · beat ${beatN}`;
      } else {
        line.textContent = 'off';
      }
      line.classList.toggle('on', running);
    }
    const lamp = $('#seqLiveLamp');
    if (lamp) lamp.classList.toggle('is-on', running);
    const start = $('#wbLiveStart');
    if (start) {
      start.classList.toggle('is-on', running);
      start.setAttribute('aria-pressed', running ? 'true' : 'false');
    }
    // §6 live state: the top-bar pill reads LIVE while the backend transport runs.
    if (running) setRunState('live', 'LIVE');
    else if (state.workbench) setRunState('ready', 'READY');
    if (status) {
      const bits = [status.dry ? 'dry' : 'device'];
      if (status.clock) bits.push(`${status.clock} clock`);
      if (status.midiPort) bits.push(`midi ${status.midiPort}`);
      if (status.oscPort) bits.push(`osc ${status.oscPort}`);
      if (Number.isFinite(Number(status.bpm))) bits.push(`${Number(status.bpm).toFixed(1)} bpm`);
      bits.push(`cue ${(Number(status.cueIndex) || 0) + 1}${status.cueName ? ` ${status.cueName}` : ''}`);
      bits.push(`B${Number(status.beat || 0).toFixed(2)}`);
      bits.push(`${Number(status.frames) || 0} frames`);
      if (status.oscMessages) bits.push(`${status.oscMessages} osc`);
      if (status.oscParams) bits.push(`${status.oscParams} param`);
      if (status.lastMessage) bits.push(String(status.lastMessage));
      if (status.device) bits.push(String(status.device));
      if (status.recording) bits.push(`rec ${Number(status.takeMoves) || 0} moves`);
      if (status.armed) bits.push('bay armed');
      if (status.scene) bits.push(`scene ${status.scene}`);
      if (status.lastFire) bits.push(String(status.lastFire));
      setText('#wbLiveRead', bits.join(' · '));
    } else {
      setText('#wbLiveRead', 'no live run');
    }
    const recKey = $('#wbRecKey');
    if (recKey) {
      const recording = Boolean(status && status.recording);
      recKey.disabled = !running;
      recKey.classList.toggle('is-on', recording);
      recKey.setAttribute('aria-pressed', recording ? 'true' : 'false');
    }
    const armKey = $('#seqTrigArm');
    if (armKey) {
      armKey.classList.toggle('is-on', Boolean(wbp().trigArm));
      armKey.setAttribute('aria-pressed', wbp().trigArm ? 'true' : 'false');
    }
    // The take row: up while a disarmed take waits to be kept or discarded.
    const takeRow = $('#wbTakeRow');
    if (takeRow) {
      const moves = wbp().take || [];
      const show = moves.length > 0 && !(status && status.recording);
      takeRow.hidden = !show;
      if (show) {
        setText('#wbTakeRead', `take · ${moves.length} move${moves.length === 1 ? '' : 's'} · KEEP writes automation`);
      }
    }
    liveControlsDisabled(running);
    updateSeqLiveSub();
    updateStageHud();
  }

  // The deck's bpm / loop edits reach the open preview engine before SAVE: coalesced to
  // one invoke per animation frame, fire-and-forget (a refusal only logs — the file is
  // written by SAVE through `project_save`'s own bpm/looping edits).
  let projectTransportRaf = 0;
  function pushProjectTransport() {
    if (projectTransportRaf) return;
    projectTransportRaf = requestAnimationFrame(() => {
      projectTransportRaf = 0;
      const doc = wbp().doc;
      if (!doc) return;
      invoke('project_transport', {
        bpm: clampWbBpm(wbp().bpm, doc.bpm),
        looping: Boolean(wbp().looping),
      }).catch((err) => logUi(`project_transport: ${errText(err)}`));
    });
  }

  function onSeqBpmInput(value) {
    const doc = wbp().doc;
    if (!doc) return;
    const bpm = clampWbBpm(value, doc.bpm);
    wbp().bpm = bpm;
    seqShowLcd('BPM', bpm.toFixed(1));
    wbMarkDirty();
    updateSeqTransportWidgets();
    pushProjectTransport();
  }

  function toggleWbLoop() {
    const doc = wbp().doc;
    if (!doc) return;
    wbp().looping = !wbp().looping;
    if (seqUi.loopKey) seqUi.loopKey.setOn(Boolean(wbp().looping));
    seqShowLcd('LOOP', wbp().looping ? 'ON' : 'OFF');
    wbMarkDirty();
    refreshSeqStatus();
    updateSeqFoot(doc);
    updateSeqTransportWidgets();
    updateSeqLiveSub();
    pushProjectTransport();
  }

  function cycleWbQuantise() {
    const sel = $('#wbQuantise');
    if (!sel || sel.disabled) return;
    const order = ['now', 'beat', 'bar'];
    const next = order[(order.indexOf(sel.value) + 1) % order.length];
    sel.value = next;
    seqShowLcd('QUANTISE', next.toUpperCase());
    updateSeqLiveSub();
    updateSeqTransportWidgets();
  }

  function updateSeqLiveSub() {
    if (!seqUi.built) return;
    const clock = $('#wbClock') ? String($('#wbClock').value || 'internal') : 'internal';
    const q = $('#wbQuantise') ? String($('#wbQuantise').value || 'beat') : 'beat';
    const port = Number($('#wbOscPort') ? $('#wbOscPort').value : 0) || 0;
    setText(
      '#seqDeckSub',
      `CLOCK ${clock === 'midi' ? 'MIDI' : clock.toUpperCase()} · QUANTISE ${q.toUpperCase()} · OSC ${port > 0 ? port : 'OFF'}`
    );
    if (seqUi.quantKey) seqUi.quantKey.setLabel(`Q ${q.toUpperCase()}`);
  }

  /// Fill the MIDI-port and output-device selects. Both listers are hardware
  /// queries: a host without MIDI/audio says so in the message bar and the dry
  /// path still works, so neither failure is fatal.
  async function wbRefreshLiveInputs() {
    const notes = [];
    const portSel = $('#wbMidiPort');
    try {
      const ports = await invoke('live_ports');
      const keep = portSel.value;
      portSel.innerHTML = '';
      const first = document.createElement('option');
      first.value = '';
      first.textContent = ports.length ? 'first port' : 'no ports';
      portSel.appendChild(first);
      for (const name of ports) {
        const opt = document.createElement('option');
        opt.value = name;
        opt.textContent = name;
        portSel.appendChild(opt);
      }
      if (ports.includes(keep)) portSel.value = keep;
      wbp().livePorts = ports;
    } catch (err) {
      wbp().livePorts = [];
      portSel.innerHTML = '';
      const none = document.createElement('option');
      none.value = '';
      none.textContent = 'MIDI unavailable';
      portSel.appendChild(none);
      notes.push(`MIDI unavailable (${errText(err)})`);
    }
    const devSel = $('#wbDevice');
    try {
      const devices = await invoke('live_devices');
      const keep = devSel.value;
      devSel.innerHTML = '';
      const dflt = document.createElement('option');
      dflt.value = '';
      dflt.textContent = 'default output';
      devSel.appendChild(dflt);
      for (const dev of devices) {
        const opt = document.createElement('option');
        opt.value = dev.id;
        opt.textContent = `${dev.name}${dev.isDefault ? ' (default)' : ''}`;
        devSel.appendChild(opt);
      }
      if (devices.some((dev) => dev.id === keep)) devSel.value = keep;
      else {
        const pref = appSettings.audioOutputDevice;
        if (pref && devices.some((dev) => dev.id === pref)) devSel.value = pref;
        else if (!pref) devSel.value = '';
      }
      wbp().liveDevices = devices;
    } catch (err) {
      devSel.innerHTML = '';
      const dflt = document.createElement('option');
      dflt.value = '';
      dflt.textContent = 'default output';
      devSel.appendChild(dflt);
      notes.push(`audio unavailable (${errText(err)})`);
    }
    if (notes.length) wbMsg(notes.join(' · '));
  }

  // A `--music` gain field: empty = default (null), one number = both channels, `gx,gy`.
  function wbGainPair(raw) {
    const text = String(raw || '').trim();
    if (!text) return null;
    const parts = text.split(',').map((p) => Number(p.trim()));
    if (parts.length < 1 || parts.length > 2 || parts.some((v) => !Number.isFinite(v))) {
      throw new Error(`gain "${text}" must be a number or gx,gy`);
    }
    return parts.length === 1 ? [parts[0], parts[0]] : [parts[0], parts[1]];
  }

  function wbLiveOptions() {
    const doc = wbp().doc;
    const clock = $('#wbClock').value;
    const port = $('#wbMidiPort').value;
    const device = $('#wbDevice').value;
    const oscPort = Math.max(0, Math.min(65535, Math.round(Number($('#wbOscPort').value) || 0)));
    const music = String($('#wbMusic').value || '').trim();
    return {
      clock,
      music: music || null,
      mixShape: wbGainPair($('#wbMixShape').value),
      mixMusic: wbGainPair($('#wbMixMusic').value),
      bpm: clock === 'internal' ? clampWbBpm(wbp().bpm, doc.bpm) : null,
      midiPort: clock === 'midi' && port ? port : null,
      quantise: $('#wbQuantise').value,
      oscPort,
      dry: Boolean($('#wbDry').checked),
      device: device || appSettings.audioOutputDevice || null,
    };
  }

  async function wbLiveStart() {
    let doc = wbp().doc;
    if (!doc) {
      wbMsg('open a .owb before going live');
      showStageError('open a .owb before going live');
      return;
    }
    // R18: the live run reads bpm/loop/triggers from disk, so save unsaved edits first
    // and abort the start if that save fails.
    if (wbp().dirty) {
      const saved = await wbSave();
      if (!saved) {
        wbMsg('live start aborted — save the project first');
        return;
      }
      doc = wbp().doc || doc;
    }
    let options;
    try {
      options = wbLiveOptions();
    } catch (err) {
      wbMsg(errText(err));
      showStageError(errText(err));
      return;
    }
    if (options.dry && options.clock === 'midi') {
      wbMsg('dry steps the internal clock: switch CLOCK to internal (or uncheck dry)');
      showStageError('dry steps the internal clock: switch CLOCK to internal (or uncheck dry)');
      return;
    }
    if (wbp().playing) wbStop(false);
    if (wbp().liveTimer) {
      clearTimeout(wbp().liveTimer);
      wbp().liveTimer = null;
    }
    const gen = ++wbp().liveGen;
    const start = $('#wbLiveStart');
    if (start) start.disabled = true;
    try {
      const status = await invoke('live_start', { path: doc.path, options });
      if (gen !== wbp().liveGen) return; // a stop won while the start was in flight
      wbp().live = status;
      wbp().liveFrames = -1;
      if (wbp().trigArm) {
        // The bay was armed before Go live: hand the arm to the new run, which starts
        // disarmed, so the first scene-jack click lands (issue #24).
        try {
          const armed = await invoke('live_arm', { armed: true });
          if (armed && gen === wbp().liveGen) wbp().live = armed;
        } catch (err) {
          logUi(`live_arm: ${errText(err)}`);
        }
      }
      hideError();
      updateWbLiveUi();
      // The live thread is now the picture's producer (issue #36): the preview draws
      // the show's published post-mix block from its frame bus.
      await renderProjectFrame(true);
      wbMsg(
        `live: ${status.dry ? 'dry run (no device)' : 'audio device'}, ${status.clock} clock` +
          `${status.midiPort ? ` (${status.midiPort})` : ''}` +
          `${status.oscPort ? `, OSC on 127.0.0.1:${status.oscPort}` : ', OSC off'}` +
          `, ${Number(status.bpm).toFixed(1)} bpm, quantise ${status.quantise}`
      );
      wbLivePoll(gen);
    } catch (err) {
      if (gen !== wbp().liveGen) return;
      wbShowError(errText(err));
      updateWbLiveUi();
    }
  }

  async function wbLiveStop(rerender = true, keepBeat = false) {
    const was = Boolean(wbp().live);
    const gen = ++wbp().liveGen;
    if (wbp().liveTimer) {
      clearTimeout(wbp().liveTimer);
      wbp().liveTimer = null;
    }
    wbp().liveFrames = -1;
    try {
      const status = await invoke('live_stop');
      if (gen !== wbp().liveGen) return; // a newer start/stop owns the strip now
      // Keep the final snapshot on screen (#110): the backend leaves it in place so the
      // strip still reports where the playhead stopped; running=false reads as LIVE OFF.
      if (status) {
        wbp().live = status;
        // keepBeat (#107): a caller that already moved the playhead (seekBeat from a cue
        // row click) must not be dragged back to where the live run stopped.
        if (was && !keepBeat && Number.isFinite(Number(status.beat))) wbp().beat = Number(status.beat);
      }
    } catch (err) {
      if (gen !== wbp().liveGen) return;
      // A refused stop must not leave the strip stuck in LIVE (B32): clear the local
      // running flag; the banner carries the reason.
      wbp().live = Object.assign({}, wbp().live || {}, { running: false, error: errText(err) });
      wbShowError(errText(err));
    }
    if (gen !== wbp().liveGen) return;
    // A live run's OSC parameter writes were live control: the backend released them on
    // stop, so drop the echo display for the ids that are not MIDI-CC bound and re-show
    // the document values on the Rack.
    releaseLiveEcho();
    updateWbLiveUi();
    if (wbp().statusFlashTimer) {
      clearTimeout(wbp().statusFlashTimer);
      wbp().statusFlashTimer = 0;
    }
    wbp().statusFlash = '';
    refreshSeqStatus();
    setProjectBeatUi();
    if (was && rerender) renderProjectFrame(true);
    scheduleSeqThumbs(0);
  }

  /// Poll the backend transport (~15 Hz) and draw the beat it reports. The poll
  /// is the only thing that advances the preview while a live run is active, so
  /// the frontend's own beat clock never fights the device.
  async function wbLivePoll(gen) {
    if (gen !== wbp().liveGen) return;
    let status;
    try {
      status = await invoke('live_status');
    } catch (err) {
      if (gen !== wbp().liveGen) return;
      wbShowError(errText(err));
      await wbLiveStop(true);
      return;
    }
    // A stop that landed while this status was in flight wins: do not revive it (#110
    // keeps a stopped snapshot in wbp().live, so the generation is the guard, not null).
    if (gen !== wbp().liveGen) return;
    wbp().live = status;
    updateWbLiveUi();
    if (status.error) {
      wbShowError(status.error);
      await wbLiveStop(false);
      return;
    }
    if (!status.running) {
      wbMsg('live: the transport stopped');
      await wbLiveStop(false);
      return;
    }
    const frames = Number(status.frames) || 0;
    if (frames !== wbp().liveFrames) {
      wbp().liveFrames = frames;
      wbp().beat = Number(status.beat) || 0;
      setProjectBeatUi();
      // The picture is the live thread's published post-mix block (issue #36): the
      // preview thread draws it latest-wins from the show's frame bus, so the poll only
      // moves the readouts. Nothing is re-evaluated for the picture here.
    }
    wbp().liveTimer = setTimeout(() => wbLivePoll(gen), 66);
  }

  function seekBeat(beat) {
    const doc = wbp().doc;
    if (!doc) return;
    if (liveActive()) wbLiveStop(false, true);
    if (wbp().playing) wbStop(false);
    const total = doc.totalBeats || 0;
    const b = Math.max(0, Math.min(total, Number(beat) || 0));
    wbp().beat = b;
    setProjectBeatUi();
    renderProjectFrame(true);
  }

  // ── SEQ deck: cue field, scene signal/look, rail, carriage, status ─────
  function cueLabel(cue) {
    if (!cue) return '—';
    const name = String(cue.resolvedOscillation || cue.oscillation || '').trim();
    if (name) return name;
    return cue.scene ? String(cue.scene) : '—';
  }

  function cueOsc(cue) {
    const doc = wbp().doc;
    if (!doc || !cue) return null;
    const name = cue.resolvedOscillation || cue.oscillation;
    return (doc.oscillations || []).find((o) => o.name === name) || null;
  }

  function cueScene(cue) {
    const doc = wbp().doc;
    if (!doc || !cue || !cue.scene) return null;
    return (doc.scenes || []).find((s) => s.name === cue.scene) || null;
  }

  function cueTransitionLabel(cue) {
    if (!cue) return 'cut';
    if (cue.transitionKind === 'cut') return 'cut';
    return `${cue.transitionKind} ${Number(cue.transitionBeats).toFixed(1)}b`;
  }

  function seqShowLcd(key, value) {
    if (!seqUi.lcd) return;
    seqUi.lcdIdle = false;
    seqUi.lcd.setKey(String(key));
    seqUi.lcd.setValue(String(value));
    seqUi.lcd.setRight('');
    if (seqUi.lcdIdleTimer) clearTimeout(seqUi.lcdIdleTimer);
    seqUi.lcdIdleTimer = setTimeout(() => {
      seqUi.lcdIdleTimer = 0;
      seqUi.lcdIdle = true;
      const doc = wbp().doc;
      if (doc) updateSeqLcd(doc, Number(wbp().beat) || 0, Number(doc.totalBeats) || 0, wbCueFor(wbp().beat));
    }, 2600);
  }

  function updateSeqLcd(doc, beat, total, cue) {
    if (!seqUi.lcd) return;
    const n = doc.cues.length;
    const bpm = Number.isFinite(Number(wbp().bpm)) ? Number(wbp().bpm) : Number(doc.bpm);
    seqUi.lcd.setKey(`BEAT ${Number(beat).toFixed(2)}`);
    seqUi.lcd.setValue(`/ ${Number(total).toFixed(1)}`);
    seqUi.lcd.setRight(
      cue
        ? `CUE ${seqPad2(cue.index + 1)} / ${seqPad2(n)} · ${cueLabel(cue).toUpperCase()} · ${bpm.toFixed(1)} BPM`
        : `EMPTY · ${bpm.toFixed(1)} BPM`
    );
  }

  function updateSeqBeatUi(doc, beat, total, cue) {
    const b = Number(beat) || 0;
    const totalT = Number(total) || 0;
    setText('#wbBeatRead', `BEAT ${b.toFixed(2)} / ${totalT.toFixed(2)}`);
    if (cue) {
      setText('#wbCueRead', `CUE ${seqPad2(cue.index + 1)} · ${cueLabel(cue).toUpperCase()}`);
      const meter = Array.isArray(doc.meter) && Number(doc.meter[0]) > 0 ? doc.meter : [4, 4];
      const barLen = Number(meter[0]) || 4;
      const bars = Math.max(1, Math.ceil(totalT / barLen));
      // Beat == total sits at the end of the last bar, not in a bar past the end.
      const bBar = totalT > 0 ? Math.min(b, Math.max(0, totalT - 1e-6)) : b;
      const barNo = Math.min(bars, Math.floor(bBar / barLen) + 1);
      const inBar = Math.floor(bBar - (barNo - 1) * barLen) + 1;
      setText('#seqBarRead', `BAR ${barNo}.${inBar} / ${bars}`);
    }
    const frac = totalT > 0 ? Math.max(0, Math.min(1, b / totalT)) : 0;
    const left = `calc(${(frac * 100).toFixed(4)}% + ${((0.5 - frac) * 22).toFixed(2)}px)`;
    const car = $('#seqCarriage');
    if (car && car.dataset.left !== left) {
      car.dataset.left = left;
      car.style.left = left;
    }
    setText('#seqCarTag', b.toFixed(2));
    const editingLcd = seqUi.lcd && typeof seqUi.lcd.isEditing === 'function' && seqUi.lcd.isEditing();
    if (seqUi.lcdIdle && !editingLcd) updateSeqLcd(doc, b, totalT, cue);
  }

  function seqFlash(msg) {
    if (!seqUi.status) return;
    wbp().statusFlash = msg;
    seqUi.status.setMessage(msg);
    if (wbp().statusFlashTimer) clearTimeout(wbp().statusFlashTimer);
    wbp().statusFlashTimer = setTimeout(() => {
      wbp().statusFlashTimer = 0;
      wbp().statusFlash = '';
      refreshSeqStatus();
    }, 3200);
  }

  function refreshSeqStatus() {
    if (!seqUi.built || !seqUi.status) return;
    const doc = wbp().doc;
    if (!doc) {
      seqUi.status.setMessage('READY · NO PROJECT');
      seqUi.status.setFile('no project');
      seqUi.status.setTempo('');
      seqUi.status.setMuted(false);
      const badge = $('#seqMutedBadge');
      if (badge) badge.hidden = true;
      return;
    }
    const bpm = Number.isFinite(Number(wbp().bpm)) ? Number(wbp().bpm) : Number(doc.bpm);
    const meter = Array.isArray(doc.meter) && doc.meter.length >= 2 ? doc.meter : [4, 4];
    const loopOn = Boolean(wbp().looping);
    if (!wbp().statusFlash) {
      seqUi.status.setMessage(
        `READY · ${doc.cues.length} CUES · ${Number(doc.totalBeats).toFixed(1)} BEATS · LOOP ${loopOn ? 'ON' : 'OFF'}`
      );
    }
    seqUi.status.setFile(`${doc.name}.owb${wbp().dirty ? ' •' : ''}`);
    seqUi.status.setTempo(
      `${bpm.toFixed(1)} BPM · ${meter[0]}/${meter[1]} · ${doc.samplesPerFrame} SMP/FRAME @ 96 KHZ`
    );
    // Muted badge: any muted oscillation in the document. The mix readout itself lives in
    // the drawer's SEQ · CUE FACTS (`#wbCueMix`) — the status strip is the same four cells
    // on every surface (message · legend · file · tempo).
    const anyMuted = (doc.oscillations || []).some((o) => o.mix && o.mix.mute);
    const muted = anyMuted;
    seqUi.status.setMuted(muted);
    const badge = $('#seqMutedBadge');
    if (badge) badge.hidden = !muted;
    if (state.stage.active) updateStageHud();
  }

  // The read-only mixer summary of the selected cue's oscillation (else the document note):
  // `mix: off`, `mix file bed.wav · smooth · A 0.0 dB · B −1.9 dB · xfade 0.25`, or
  // `mix: per oscillation (document)`. Shown in the drawer's SEQ · CUE FACTS.
  function seqMixSummary(doc) {
    const cue = doc.cues[wbp().cue] || null;
    const osc = cue ? cueOsc(cue) : null;
    const mixList = (doc.oscillations || []).filter((o) => o.mix && o.mix.source && o.mix.source !== 'none');
    if (osc && osc.mix && osc.mix.source && osc.mix.source !== 'none') {
      const m = osc.mix;
      const base = String(m.path || '').split(/[\\/]/).pop() || 'bed.wav';
      const src = m.source === 'stream' ? `stream ${m.device || 'default'}` : `${m.source} ${base}`;
      return `mix ${src} · ${m.law} · A ${Number(m.gainA).toFixed(1)} dB · B ${Number(m.gainB).toFixed(1)} dB · xfade ${Number(m.xfade).toFixed(2)}`;
    }
    return mixList.length ? 'mix: per oscillation (document)' : 'mix: off';
  }

  // A free oscillation name for the open project: `base` when free, else `base-2`,
  // `base-3`, … (the same rule as `Project::unique_oscillation_name`).
  function uniqueOscName(doc, base) {
    const names = new Set((doc.oscillations || []).map((o) => String(o.name)));
    const stem = String(base || '').trim() || 'osc';
    if (!names.has(stem)) return stem;
    let n = 2;
    while (names.has(`${stem}-${n}`)) n += 1;
    return `${stem}-${n}`;
  }

  // The `+ OSC` name base: the Rack's loaded document stem (never `rack` / `untitled`).
  function rackOscBaseName() {
    const pn = state.projectName && state.projectName !== 'untitled.owbproj' ? state.projectName : '';
    const stem = pn ? oscStem(pn) : '';
    return stem && stem !== 'rack' ? stem : 'osc';
  }

  function updateSeqFacts() {
    if (!seqUi.built) return;
    const doc = wbp().doc;
    const cue = doc ? doc.cues[wbp().cue] : null;
    const osc = cue ? cueOsc(cue) : null;
    setText('#seqFactLook', String(state.preview.look || 'scope').toUpperCase());
    setText('#seqFactProfile', String((osc && osc.profile) || state.preview.profile || 'ideal-dc').toUpperCase());
    setText('#seqFactRaster', String(Number(state.preview.res) || 512));
    const look = state.preview.look || 'scope';
    setText('#seqFactLook', String(look).toUpperCase());
  }

  // Cue-field gating. A cue-dependent control (kind / ease / beats / len / scene / look /
  // delete / move) needs a selected cue; `+ OSC` and `IMPORT .osc` need only a document
  // (the untitled draft has no cue yet — they add the first oscillation and its cue);
  // `+ CUE` needs a cue to copy or an oscillation to point at.
  function seqSetCueControlsDisabled(disabled, opts = {}) {
    const noCue = Boolean(disabled) || !opts.hasCue;
    for (const h of [seqUi.kindSw, seqUi.easeSw, seqUi.beatsKnob, seqUi.lenKnob]) {
      if (h && typeof h.setDisabled === 'function') h.setDisabled(noCue);
    }
    for (const ent of Object.values(seqUi.sceneKnobs || {})) ent.knob.setDisabled(noCue);
    for (const ent of Object.values(seqUi.lookKnobs || {})) ent.knob.setDisabled(noCue);
    for (const id of ['#seqCueMovePrev', '#seqCueMoveNext', '#seqCueDel']) {
      const el = $(id);
      if (el) el.disabled = noCue;
    }
    const add = $('#seqCueAdd');
    if (add) add.disabled = Boolean(disabled) || !opts.canAdd;
    for (const id of ['#seqOscAdd', '#seqOscImport']) {
      const el = $(id);
      if (el) el.disabled = Boolean(disabled);
    }
  }

  function updateSeqTransportWidgets() {
    if (!seqUi.built) return;
    const doc = wbp().doc;
    const live = liveActive();
    const bpm = Number.isFinite(Number(wbp().bpm)) ? Number(wbp().bpm) : (doc ? Number(doc.bpm) : 120);
    if (seqUi.bpmKnob) {
      seqUi.bpmKnob.setDisabled(!doc || live);
      if (doc) seqUi.bpmKnob.setValue(bpm, { raw: true });
    }
    setText('#seqBpmRead', Number.isFinite(bpm) ? bpm.toFixed(1) : '—');
    if (seqUi.loopKey) {
      seqUi.loopKey.setOn(Boolean(wbp().looping));
      seqUi.loopKey.setDisabled(!doc || live);
    }
    if (seqUi.quantKey) seqUi.quantKey.setDisabled(!doc || live);
    // Play / step need a cue: the untitled draft has none until `+ OSC` / `IMPORT .osc`.
    const hasCues = Boolean(doc && doc.cues.length);
    const play = $('#wbPlay');
    if (play) play.disabled = !hasCues || live;
    const rew = $('#wbRewind');
    if (rew) rew.disabled = !hasCues || live;
    const prev = $('#wbPrev');
    if (prev) prev.disabled = !hasCues;
    const next = $('#wbNext');
    if (next) next.disabled = !hasCues;
    const slider = $('#wbBeat');
    if (slider) slider.disabled = !hasCues || live;
    const liveStart = $('#wbLiveStart');
    if (liveStart) liveStart.disabled = !hasCues || live;
    const liveStop = $('#wbLiveStop');
    if (liveStop) liveStop.disabled = !live;
    updateSeqLiveSub();
  }

  function updateSeqFoot(doc) {
    if (!doc) return;
    const total = Number(doc.totalBeats) || 0;
    const bpm = Number.isFinite(Number(wbp().bpm)) ? Number(wbp().bpm) : Number(doc.bpm);
    const meter = Array.isArray(doc.meter) && doc.meter.length >= 2 ? doc.meter : [4, 4];
    const start = wbp().page * SEQ_CUE_PAGE;
    const end = Math.min(doc.cues.length, start + SEQ_CUE_PAGE);
    setText(
      '#seqFootLeft',
      `RAIL ${seqPad2(start + 1)}–${seqPad2(end)} · SPAN ${total.toFixed(1)} B · ${bpm.toFixed(1)} BPM · ${meter[0]}/${meter[1]} · LOOP ${wbp().looping ? 'ON' : 'OFF'}`
    );
  }

  function updateSeqDeckHeader(doc) {
    const total = Number(doc.totalBeats) || 0;
    const meter = Array.isArray(doc.meter) && doc.meter.length >= 2 ? doc.meter : [4, 4];
    setText(
      '#wbCueCount',
      `${seqPad2(doc.cues.length)} CUE MODULES · ${total.toFixed(1)} BEATS · ${meter[0]}/${meter[1]}`
    );
  }

  function renderSeqRuler(doc) {
    if (!doc.cues.length) {
      // Empty draft: no span to rule — same clean ruler as the no-document deck.
      wbp().rulerKey = '';
      const nums = $('#seqRulerNums');
      if (nums) nums.innerHTML = '';
      const ticks = $('#seqRulerTicks');
      if (ticks) {
        ticks.style.setProperty('--sd-bars', '1');
        ticks.style.setProperty('--sd-ticks', '1');
      }
      const slider = $('#wbBeat');
      if (slider) {
        slider.max = '0';
        slider.value = '0';
      }
      return;
    }
    const total = Math.max(0.001, Number(doc.totalBeats) || 0);
    const meter = Array.isArray(doc.meter) && Number(doc.meter[0]) > 0 ? doc.meter : [4, 4];
    const barLen = Number(meter[0]) || 4;
    const bars = Math.max(1, Math.ceil(total / barLen));
    const key = `${total.toFixed(4)}:${barLen}`;
    if (wbp().rulerKey !== key) {
      wbp().rulerKey = key;
      const nums = $('#seqRulerNums');
      if (nums) {
        nums.innerHTML = '';
        const step = total > 32 ? 4 : total > 12 ? 2 : 1;
        const marks = [];
        for (let v = 0; v < total - 1e-9; v += step) marks.push(Math.round(v * 1000) / 1000);
        // When the end label is wider than the tick labels (e.g. 100.26), drop the last
        // tick before it so the two printed numbers do not collide.
        if (marks.length && String(total).length > 2 && total - marks[marks.length - 1] < step * 1.2) {
          marks.pop();
        }
        marks.push(Math.round(total * 1000) / 1000);
        marks.forEach((v, i) => {
          const s = seqEl('span', i === marks.length - 1 ? 'last' : null, String(v));
          s.style.left = `${(v / total) * 100}%`;
          nums.appendChild(s);
        });
      }
      const ticks = $('#seqRulerTicks');
      if (ticks) {
        ticks.style.setProperty('--sd-bars', String(bars));
        ticks.style.setProperty('--sd-ticks', String(Math.max(1, Math.round(total))));
      }
    }
    const slider = $('#wbBeat');
    if (slider && slider.max !== String(total)) slider.max = String(total);
  }

  // ── SEQ deck thumbnails (issue #22) ────────────────────────────────────
  // Every cue module's glass tile carries the full render of the cue's first **settled**
  // frame (`project_thumbnail`): the cue's look, the project's first-cue profile, the
  // full-raster CRT composite, single exposure — byte-identical to
  // `owb project render --out --beat <startBeat + transitionBeats>` at the same raster.
  // The settled beat is used so a blend/morph cue shows itself rather than the outgoing
  // cue at amount 0 (`Project::locate` keeps `outgoing` while `beat_in_cue < span`); for
  // a cut cue it is the cue's start beat. Thumbnails are cached by a fingerprint of
  // everything the frame depends on — raster, document tempo, sample budget and path,
  // the project render profile (the first cue's oscillation), the cue, its oscillation
  // and its scene — so a cue edit invalidates its own tile and every tile whose cue the
  // edit changed (a LEN edit moves the following cues' start beats). Only the
  // visible nine-cue page is rendered, one request at a time, and never while the
  // preview plays or a cue edit is in flight.
  const SEQ_THUMB_CACHE_MAX = 96;

  function seqThumbRaster() {
    return Math.max(1, Math.round(Number(state.preview.res) || 512));
  }

  function seqThumbKey(doc, cue, raster) {
    if (!doc || !cue) return '';
    const oscs = doc.oscillations || [];
    const findOsc = (c) => (c ? oscs.find((o) => o.name === (c.resolvedOscillation || c.oscillation)) || null : null);
    const osc = findOsc(cue);
    const scene = cue.scene ? (doc.scenes || []).find((s) => s.name === cue.scene) || null : null;
    const first = doc.cues && doc.cues[0];
    const firstOsc = findOsc(first);
    return JSON.stringify([
      raster,
      Number(doc.bpm) || 0,
      Number(doc.samplesPerFrame) || 0,
      firstOsc ? firstOsc.profile : '',
      doc.path || '',
      cue,
      osc,
      scene,
    ]);
  }

  function seqThumbStore(key, reply) {
    const thumbs = wbp().thumbs;
    if (!thumbs) return;
    const url = `data:image/png;base64,${reply.pngBase64}`;
    thumbs.delete(key);
    thumbs.set(key, {
      url,
      beat: Number(reply.beat) || 0,
      width: Number(reply.width) || 0,
    });
    while (thumbs.size > SEQ_THUMB_CACHE_MAX) {
      thumbs.delete(thumbs.keys().next().value);
    }
  }

  function seqThumbTitle(entry) {
    return `Rendered frame at beat ${entry.beat.toFixed(2)} — ${entry.width}² full render`;
  }

  function seqThumbApplyDom(cueIndex, key) {
    const entry = wbp().thumbs ? wbp().thumbs.get(key) : null;
    const mod = document.querySelector(`#seqRail .sd-mod[data-index="${Number(cueIndex)}"]`);
    const glass = mod ? mod.querySelector('.sd-m-glass') : null;
    if (!glass || glass.dataset.thumbKey !== key || !entry) return;
    let img = glass.querySelector('img');
    if (!img) {
      img = document.createElement('img');
      img.alt = '';
      img.decoding = 'async';
      img.draggable = false;
      img.src = entry.url;
      glass.appendChild(img);
    } else if (img.dataset.thumbKey === key && glass.classList.contains('has-thumb')) {
      return;
    }
    img.dataset.thumbKey = key;
    glass.classList.add('has-thumb');
    glass.title = seqThumbTitle(entry);
  }

  // Paint the visible deck's cached thumbnails onto its tiles without a request. A reply
  // that landed while the transport played is stored but left dark (issue #72); once the
  // deck is idle again the pump applies it from the cache. Idempotent: a tile already
  // showing its entry is left untouched.
  function seqThumbApplyCached() {
    const doc = wbp().doc;
    if (!doc || !doc.cues.length) return;
    const thumbs = wbp().thumbs;
    if (!thumbs || !thumbs.size) return;
    const raster = seqThumbRaster();
    const start = wbp().page * SEQ_CUE_PAGE;
    const slice = doc.cues.slice(start, start + SEQ_CUE_PAGE);
    for (const cue of slice) {
      const key = seqThumbKey(doc, cue, raster);
      if (key && thumbs.has(key)) seqThumbApplyDom(Number(cue.index), key);
    }
  }

  function seqThumbMissing() {
    const doc = wbp().doc;
    if (!doc || !doc.cues.length) return [];
    const raster = seqThumbRaster();
    const start = wbp().page * SEQ_CUE_PAGE;
    const slice = doc.cues.slice(start, start + SEQ_CUE_PAGE);
    const thumbs = wbp().thumbs || new Map();
    const out = [];
    for (const cue of slice) {
      const key = seqThumbKey(doc, cue, raster);
      if (!key || thumbs.has(key)) continue;
      out.push({ cueIndex: Number(cue.index), key, raster });
    }
    return out;
  }

  function scheduleSeqThumbs(delay = 120) {
    const p = wbp();
    if (p.thumbTimer) clearTimeout(p.thumbTimer);
    p.thumbTimer = setTimeout(() => {
      p.thumbTimer = 0;
      pumpSeqThumbs();
    }, delay);
  }

  // One thumbnail request at a time, only while the SEQ deck is visible and nothing else
  // owns the render worker: playback, a live run, an in-flight cue-edit batch or a dirty
  // deck (an edit not yet written) all come first — the worker's document would be ahead
  // of the one on screen, and a thumbnail between preview frames costs cadence.
  async function pumpSeqThumbs() {
    const p = wbp();
    if (p.thumbBusy) return;
    if (!state.workbench || p.playing || liveActive() || seqEdits.inflight || p.dirty) return;
    p.thumbBusy = true;
    try {
      seqThumbApplyCached();
      for (;;) {
        if (!state.workbench || wbp().playing || liveActive() || seqEdits.inflight || wbp().dirty) return;
        const next = seqThumbMissing()[0];
        if (!next) return;
        let reply;
        try {
          reply = await invoke('project_thumbnail', {
            req: { cueIndex: next.cueIndex, resolution: next.raster },
          });
        } catch (err) {
          logUi(`project_thumbnail: ${errText(err)}`);
          const mod = document.querySelector(`#seqRail .sd-mod[data-index="${Number(next.cueIndex)}"]`);
          const glass = mod ? mod.querySelector('.sd-m-glass') : null;
          if (glass && glass.dataset.thumbKey === next.key) {
            glass.title = `Thumbnail failed — ${errText(err)}`;
          }
          return;
        }
        if (!reply || !reply.pngBase64) return;
        seqThumbStore(next.key, reply);
        // The reply is filed under the fingerprint the request was built for; show it only
        // when that state is still the one on screen (a save that landed meanwhile rebuilds
        // the rail and asks for the new key).
        const cur = wbp().doc;
        const cue = cur && cur.cues[next.cueIndex];
        if (!cur || !cue || seqThumbKey(cur, cue, next.raster) !== next.key) continue;
        // A request launched just before Space (or GO LIVE) was pressed returns during
        // playback: keep it cached, leave the tile dark, and let the pump paint it once the
        // transport stops (issue #72).
        if (wbp().playing || liveActive()) return;
        seqThumbApplyDom(next.cueIndex, next.key);
      }
    } finally {
      p.thumbBusy = false;
    }
  }

  function updateSeqRail(doc) {
    const rail = $('#seqRail');
    if (!rail) return;
    const pages = Math.max(1, Math.ceil(doc.cues.length / SEQ_CUE_PAGE));
    wbp().page = Math.max(0, Math.min(pages - 1, Number(wbp().page) || 0));
    const start = wbp().page * SEQ_CUE_PAGE;
    const slice = doc.cues.slice(start, start + SEQ_CUE_PAGE);
    rail.innerHTML = '';
    rail.style.gridTemplateColumns = slice.length
      ? slice.map((c) => `${Math.max(0.05, Number(c.lengthBeats) || 1)}fr`).join(' ')
      : 'repeat(9, 1fr)';
    for (const cue of slice) {
      const idx = Number(cue.index);
      const mod = document.createElement('button');
      mod.type = 'button';
      mod.className = 'sd-mod';
      mod.dataset.index = String(idx);
      if (idx === wbp().cue) mod.classList.add('sel');
      if (Number(cue.lengthBeats) <= 4) mod.classList.add('narrow');
      mod.title = `${seqPad2(idx + 1)} ${cueLabel(cue)} — ${Number(cue.lengthBeats).toFixed(1)} beats at ${Number(cue.startBeat).toFixed(2)}`;
      const top = seqEl('span', 'sd-m-top');
      const led = seqEl('i', 'sd-m-led');
      if (idx === wbp().cue) led.classList.add('on');
      top.append(led, seqEl('span', 'sd-m-tr', cueTransitionLabel(cue)));
      const body = seqEl('span', 'sd-m-body');
      const ramp = seqEl('span', 'sd-m-ramp');
      const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
      svg.setAttribute('viewBox', '0 0 20 100');
      svg.setAttribute('preserveAspectRatio', 'none');
      svg.setAttribute('aria-hidden', 'true');
      const use = document.createElementNS('http://www.w3.org/2000/svg', 'use');
      const kind = SEQ_KINDS.includes(cue.transitionKind) ? cue.transitionKind : 'cut';
      use.setAttribute('href', `#r-${kind}`);
      svg.appendChild(use);
      ramp.appendChild(svg);
      const glass = seqEl('span', 'sd-m-glass');
      const thumbKey = seqThumbKey(doc, cue, seqThumbRaster());
      glass.dataset.thumbKey = thumbKey;
      const thumb = thumbKey && wbp().thumbs ? wbp().thumbs.get(thumbKey) : null;
      if (thumb) {
        const img = document.createElement('img');
        img.alt = '';
        img.decoding = 'async';
        img.draggable = false;
        img.dataset.thumbKey = thumbKey;
        img.src = thumb.url;
        glass.appendChild(img);
        glass.classList.add('has-thumb');
        glass.title = seqThumbTitle(thumb);
      } else {
        glass.title = 'Rendering cue thumbnail…';
      }
      body.append(ramp, glass);
      const foot = seqEl('span', 'sd-m-foot');
      foot.append(
        seqEl('span', 'sd-m-ix', seqPad2(idx + 1)),
        seqEl('span', 'sd-m-len', `${Number(cue.lengthBeats).toFixed(1)} b`)
      );
      mod.append(top, body, foot, seqEl('span', 'sd-m-name', cueLabel(cue)));
      rail.appendChild(mod);
    }
    scheduleSeqThumbs();
    const ctl = $('#seqPageCtl');
    if (ctl) ctl.hidden = pages <= 1;
    setText('#seqPageLabel', `${seqPad2(start + 1)}–${seqPad2(Math.max(start + 1, Math.min(doc.cues.length, start + slice.length)))}`);
    const prev = $('#seqPagePrev');
    const next = $('#seqPageNext');
    if (prev) prev.disabled = wbp().page <= 0;
    if (next) next.disabled = wbp().page >= pages - 1;
  }

  function updateSeqSelection(index, opts = {}) {
    const doc = wbp().doc;
    if (!doc || !doc.cues.length) return;
    const i = Math.max(0, Math.min(doc.cues.length - 1, Math.round(Number(index) || 0)));
    const changed = wbp().selCue !== i || Boolean(opts.force);
    wbp().cue = i;
    wbp().selCue = i;
    if (!opts.keepPage) {
      const page = Math.floor(i / SEQ_CUE_PAGE);
      if (Number.isFinite(page)) wbp().page = page;
    }
    if (!opts.skipRail) updateSeqRail(doc);
    else {
      for (const mod of $$('#seqRail .sd-mod')) {
        const on = Number(mod.dataset.index) === i;
        mod.classList.toggle('sel', on);
        const led = mod.querySelector('.sd-m-led');
        if (led) led.classList.toggle('on', on);
      }
    }
    updateSeqCueField(doc);
    updateSeqSceneUi(doc);
    updateSeqFoot(doc);
    updateSeqDrawerFacts(doc, i);
    if (changed) updateSeqFacts();
  }

  function updateSeqCueField(doc) {
    const i = wbp().cue;
    const cue = doc.cues[i];
    if (!cue) return;
    const label = cueLabel(cue).toUpperCase();
    setText('#seqCueTitle', `CUE ${seqPad2(i + 1)} · ${label}`);
    const kindIdx = Math.max(0, SEQ_KINDS.indexOf(cue.transitionKind));
    const easeIdx = Math.max(0, SEQ_EASES.indexOf(cue.transitionEase));
    if (seqUi.kindSw) seqUi.kindSw.setIndex(kindIdx);
    if (seqUi.easeSw) seqUi.easeSw.setIndex(easeIdx);
    const storedBeats = Number.isFinite(Number(cue.transitionStoredBeats))
      ? Number(cue.transitionStoredBeats)
      : Number(cue.transitionBeats);
    if (seqUi.beatsKnob) {
      // A loaded transition may span more than the default 64-beat max: raise the knob's
      // bound instead of silently truncating it on the next edit (B29).
      if (typeof seqUi.beatsKnob.setMax === 'function') {
        seqUi.beatsKnob.setMax(Math.max(64, Math.ceil(storedBeats)));
      }
      seqUi.beatsKnob.setValue(storedBeats, { raw: true });
    }
    if (seqUi.lenKnob) seqUi.lenKnob.setValue(Number(cue.lengthBeats), { raw: true });
    setText('#seqCueStart', Number(cue.startBeat).toFixed(2));
    setText('#seqCueEnd', Number(cue.endBeat).toFixed(2));
    const len = doc.cues.length;
    const busy = liveActive();
    const del = $('#seqCueDel');
    if (del) del.disabled = busy || len <= 1;
    const mp = $('#seqCueMovePrev');
    const mn = $('#seqCueMoveNext');
    if (mp) mp.disabled = busy || i <= 0;
    if (mn) mn.disabled = busy || i >= len - 1;
    const add = $('#seqCueAdd');
    if (add) add.disabled = busy;

    // AFTER THIS CUE: the following cues with their transition at their start beat,
    // then the loop note when the document loops.
    const remain = len - i - 1;
    const after = $('#seqAfterList');
    if (after) {
      after.innerHTML = '';
      const show = Math.min(remain, 4);
      for (let k = 1; k <= show; k++) {
        const c = doc.cues[i + k];
        const row = seqEl('div', 'sd-aft-r');
        const left = seqEl('span');
        left.append(seqEl('b', null, seqPad2(i + k + 1)), document.createTextNode(` ${cueLabel(c)}`));
        const tl = cueTransitionLabel(c);
        row.append(left, seqEl('span', null, `${tl} at ${Number(c.startBeat).toFixed(2)}`));
        after.appendChild(row);
      }
      if (remain > show) {
        after.appendChild(seqEl('div', 'sd-aft-more', `… ${remain - show} more cue${remain - show > 1 ? 's' : ''}`));
      }
      if (doc.looping && doc.cues.length) {
        const first = doc.cues[0];
        const row = seqEl('div', 'sd-aft-r last');
        const left = seqEl('span');
        left.append(seqEl('b', null, '↻'), document.createTextNode(` Loop → ${seqPad2(1)} ${cueLabel(first)}`));
        row.append(left, seqEl('span', null, `at ${Number(doc.totalBeats).toFixed(2)}`));
        after.appendChild(row);
      }
    }
    const nexts = [];
    for (let k = 1; k <= Math.min(remain, 4); k++) nexts.push(seqPad2(i + k + 1));
    if (doc.looping && len) nexts.push(`→ ${seqPad2(1)}`);
    setText('#seqAfterIx', nexts.length ? nexts.join(' · ') : 'end');

    const nextCue = doc.cues[i + 1] || (doc.looping ? doc.cues[0] : null);
    const outKind = nextCue ? String(nextCue.transitionKind || 'cut').toUpperCase() : 'END';
    const inText = cue.transitionKind === 'cut'
      ? 'IN CUT'
      : `IN ${String(cue.transitionKind).toUpperCase()} ${Number(cue.transitionBeats).toFixed(1)}B ${String(cue.transitionEase).toUpperCase()}`;
    setText(
      '#seqFootRight',
      `CUE ${seqPad2(i + 1)} ${label} · ${inText} · OUT ${outKind} · LEN ${Number(cue.lengthBeats).toFixed(1)} B`
    );
  }

  function updateSeqDrawerFacts(doc, i) {
    const cue = doc.cues[i];
    if (!cue) return;
    const osc = cueOsc(cue);
    const scene = cueScene(cue);
    const look = (scene && scene.look) || null;
    const motion = (scene && scene.motion) || null;
    setText('#wbCueTag', `CUE ${i + 1}`);
    setText('#wbCueOsc', cue.scene ? `${cueLabel(cue)} (scene ${cue.scene})` : cueLabel(cue));
    setText('#wbCueProfile', cue.profile || '—');
    setText('#wbCueMix', seqMixSummary(doc));
    setText(
      '#wbCueMotion',
      motion
        ? `${motion.mode} · ${Number(motion.periodBeats).toFixed(1)} b · amp ${Number(motion.amp).toFixed(2)}`
        : (osc ? `${osc.motion} · ${Number(osc.motionPeriodBeats).toFixed(1)} b · amp ${Number(osc.motionAmp).toFixed(2)}` : '—')
    );
    const lookExp = look ? look.exposure : (osc ? osc.exposure : null);
    const lookBloom = look ? look.bloom : (osc ? osc.bloom : null);
    const lookHalo = look ? look.halo : (osc ? osc.halo : null);
    setText(
      '#wbCueLook',
      lookExp != null
        ? `exp ${Number(lookExp).toFixed(2)} · bloom ${Number(lookBloom).toFixed(2)} · halo ${Number(lookHalo).toFixed(3)}`
        : '—'
    );
    setText(
      '#wbCueBeats',
      `${Number(cue.startBeat).toFixed(2)} → ${Number(cue.endBeat).toFixed(2)} (${Number(cue.lengthBeats).toFixed(2)} b)`
    );
    setText(
      '#wbCueTrans',
      cue.transitionKind === 'cut'
        ? 'cut (hard)'
        : `${cue.transitionKind} ${Number(cue.transitionBeats).toFixed(2)} b · ${cue.transitionEase}`
    );
    setText('#wbCueNodes', osc ? String(osc.nodes) : '—');
    const graph = $('#wbCueGraph');
    if (graph && osc && document.activeElement !== graph) {
      const json = osc.graphJson || '';
      if (graph.value !== json) graph.value = json;
    }
  }

  function updateSeqSceneUi(doc) {
    if (!seqUi.built) return;
    const docNow = doc || wbp().doc;
    if (!docNow || !docNow.cues.length) {
      for (const ent of Object.values(seqUi.sceneKnobs || {})) ent.knob.setDisabled(true);
      for (const ent of Object.values(seqUi.lookKnobs || {})) ent.knob.setDisabled(true);
      setText('#seqSceneIx', '00');
      setText('#seqLookCaption', SEQ_LOOK_CAPTION);
      const note = $('#seqChainNote');
      if (note) {
        note.textContent = '';
        note.append(
          seqEl('span', null, 'scene —'),
          seqEl('span', null, 'fit → warp → motion → transform → scan → out')
        );
      }
      updateSeqFacts();
      return;
    }
    const i = wbp().cue;
    const cue = docNow.cues[i];
    if (!cue) return;
    const scene = cueScene(cue);
    const osc = cueOsc(cue);
    setText('#seqSceneIx', seqPad2(i + 1));

    const sceneValue = (id) => {
      const ent = seqUi.sceneKnobs[id];
      const spec = ent ? ent.spec : (paramSpecs.get(id) || { default: 0 });
      if (scene && scene.params && Number.isFinite(Number(scene.params[id]))) return Number(scene.params[id]);
      if (id === 'motion.amp' && osc && Number.isFinite(Number(osc.motionAmp))) return Number(osc.motionAmp);
      if (id === 'motion.period_beats' && osc && Number.isFinite(Number(osc.motionPeriodBeats))) return Number(osc.motionPeriodBeats);
      return Number.isFinite(Number(spec.default)) ? Number(spec.default) : 0;
    };
    const vals = {};
    for (const id of ['fit.margin', 'warp.amount', 'motion.amp', 'motion.period_beats']) {
      vals[id] = sceneValue(id);
      const ent = seqUi.sceneKnobs[id];
      if (ent) ent.knob.setValue(vals[id], { raw: true });
    }
    const note = $('#seqChainNote');
    if (note) {
      const keys = scene ? Object.keys(scene.params || {}) : [];
      const bits = keys.length
        ? keys.map((k) => `${k} ${Number(scene.params[k]).toFixed(3)}`).join(', ')
        : 'no scene overrides';
      note.textContent = '';
      note.append(
        seqEl('span', null, `scene ${scene ? scene.name : '(none — edits create one)'} · ${bits}`),
        seqEl('span', null, `fit ${vals['fit.margin'].toFixed(2)} → warp ${vals['warp.amount'].toFixed(2)} → motion ${vals['motion.amp'].toFixed(2)} @ ${vals['motion.period_beats'].toFixed(1)} b`),
        seqEl('span', null, '→ transform → scan → out')
      );
    }

    // Look: scene override when the cue has a scene, else the document/oscillation
    // values (and per-cue preview-only overrides for a cue with no scene).
    const lookSrc = scene && scene.look
      ? { exposure: scene.look.exposure, bloom: scene.look.bloom, halo: scene.look.halo, persistence: scene.look.slowFrac }
      : (scene
        ? { exposure: osc ? osc.exposure : null, bloom: osc ? osc.bloom : null, halo: osc ? osc.halo : null, persistence: osc ? osc.slowFrac : null }
        : null);
    const ov = wbp().sceneOverrides[i] || {};
    for (const [id, field] of [['look.exposure', 'exposure'], ['look.bloom', 'bloom'], ['look.halo', 'halo'], ['look.persistence', 'persistence']]) {
      const ent = seqUi.lookKnobs[id];
      if (!ent) continue;
      let value;
      if (lookSrc) {
        value = Number(lookSrc[field]);
        if (!Number.isFinite(value)) value = ent.spec.default;
      } else if (Number.isFinite(Number(ov[field]))) {
        value = Number(ov[field]);
      } else if (osc && Number.isFinite(Number(osc[field === 'persistence' ? 'slowFrac' : field]))) {
        value = Number(osc[field === 'persistence' ? 'slowFrac' : field]);
      } else if (Number.isFinite(Number(state.paramValues[id]))) {
        value = Number(state.paramValues[id]);
      } else {
        value = ent.spec.default;
      }
      ent.knob.setValue(value, { raw: true });
    }
    const scrCap = $('#seqLookCaption');
    if (scrCap) {
      const cap = scene
        ? `SCENE ${String(scene.name).toUpperCase()} · PREVIEW ONLY · NEVER IN THE AUDIO`
        : 'DOCUMENT · PREVIEW ONLY · NEVER IN THE AUDIO';
      if (scrCap.textContent !== cap) scrCap.textContent = cap;
    }
    updateSeqFacts();
  }

  function updateSeqDoc() {
    if (!seqUi.built) return;
    updateRackContext();
    const doc = wbp().doc;
    const hint = $('#wbHint');
    if (!doc) {
      if (hint) {
        hint.hidden = false;
        hint.textContent = 'Open a .owb to load its cues';
      }
      setText('#seqCueTitle', 'Cue —');
      setText('#wbCueCount', '0 CUE MODULES · 0.0 BEATS · 4/4');
      setText('#wbEmpty span', 'NO PROJECT');
      setText('#seqCueStart', '0.00');
      setText('#seqCueEnd', '0.00');
      setText('#seqAfterIx', '—');
      setText('#seqFootLeft', 'RAIL — · SPAN —');
      setText('#seqFootRight', 'CUE — · IN — · LEN —');
      setText('#wbOsdCue', 'SCENE —');
      setText('#wbOsdBeat', 'BEAT 0.00');
      setText('#wbOsdRes', '512²');
      setText('#wbOsdProfile', 'IDEAL-DC');
      setText('#seqScopeHz', '60.00');
      setText('#wbBeatLine', 'FRAME 000 · 0.000 S · 1600 SMP @ 96 KHZ');
      setText('#wbOsdMs', '— ms');
      setText('#wbBeatRead', 'BEAT 0.00 / 0.00');
      setText('#wbCueRead', 'CUE —');
      setText('#seqBarRead', 'BAR 1.1 / 1');
      const after = $('#seqAfterList');
      if (after) after.innerHTML = '';
      const rail = $('#seqRail');
      if (rail) {
        rail.innerHTML = '';
        rail.style.gridTemplateColumns = 'repeat(9, 1fr)';
      }
      const nums = $('#seqRulerNums');
      if (nums) nums.innerHTML = '';
      const ticks = $('#seqRulerTicks');
      if (ticks) {
        ticks.style.setProperty('--sd-bars', '1');
        ticks.style.setProperty('--sd-ticks', '1');
      }
      const slider = $('#wbBeat');
      if (slider) {
        slider.max = '0';
        slider.value = '0';
      }
      const pageCtl = $('#seqPageCtl');
      if (pageCtl) pageCtl.hidden = true;
      wbp().selCue = -1;
      wbp().rulerKey = '';
      wbp().triggersKey = '';
      renderTriggerRows();
      renderSeqJackBay();
      seqSetCueControlsDisabled(true);
      updateSeqTransportWidgets();
      updateSeqSceneUi(null);
      refreshSeqStatus();
      if (seqUi.lcd) {
        seqUi.lcd.setKey('BEAT 0.00');
        seqUi.lcd.setValue('/ 0.0');
        seqUi.lcd.setRight('NO PROJECT');
      }
      updateWbTransport();
      return;
    }
    const hasCue = doc.cues.length > 0;
    if (hint) {
      // The untitled draft (`project_new`) has no cue yet: point at the two controls that
      // add the first one.
      hint.hidden = hasCue;
      hint.textContent = 'Untitled — + OSC or IMPORT .osc adds the first cue · SAVE writes the .owb';
    }
    if (!hasCue) setText('#wbEmpty span', 'EMPTY PROJECT');
    if (!Number.isFinite(Number(wbp().bpm))) wbp().bpm = Number(doc.bpm) || 120;
    if (typeof wbp().looping !== 'boolean') wbp().looping = Boolean(doc.looping);
    if (!Array.isArray(wbp().triggers)) wbp().triggers = (doc.triggers || []).map(parseTriggerRow);
    wbp().cueLengthBeats = doc.cues.map((c) => Number(c.lengthBeats));
    const pages = Math.max(1, Math.ceil(doc.cues.length / SEQ_CUE_PAGE));
    wbp().page = Math.max(0, Math.min(pages - 1, Number(wbp().page) || 0));
    updateSeqDeckHeader(doc);
    renderSeqRuler(doc);
    updateSeqRail(doc);
    if (hasCue) {
      wbp().cue = Math.max(0, Math.min(doc.cues.length - 1, Number(wbp().cue) || 0));
      updateSeqSelection(wbp().cue, { force: true, skipRail: true, keepPage: true });
    } else {
      // Empty draft: the deck reads zero and the cue field is blank; only `+ OSC` /
      // `IMPORT .osc` (and `+ CUE` once an oscillation is there) are enabled.
      wbp().cue = 0;
      wbp().selCue = -1;
      setText('#seqCueTitle', 'Cue —');
      setText('#seqCueStart', '0.00');
      setText('#seqCueEnd', '0.00');
      setText('#seqAfterIx', '—');
      setText('#seqFootLeft', 'RAIL — · SPAN 0.0 B');
      setText('#seqFootRight', 'CUE — · IN — · LEN —');
      setText('#wbCueRead', 'CUE —');
      setText('#seqBarRead', 'BAR 1.1 / 1');
      setText('#wbOsdCue', 'SCENE —');
      const after = $('#seqAfterList');
      if (after) after.innerHTML = '';
      updateSeqSceneUi(null);
      const slider = $('#wbBeat');
      if (slider) {
        slider.max = '0';
        slider.value = '0';
      }
      const pageCtl = $('#seqPageCtl');
      if (pageCtl) pageCtl.hidden = true;
    }
    const tk = JSON.stringify(doc.triggers || []);
    if (tk !== wbp().triggersKey) {
      wbp().triggersKey = tk;
      renderTriggerRows();
    }
    renderSeqJackBay();
    renderSeqTriggerTableIfOpen();
    seqSetCueControlsDisabled(false, {
      hasCue,
      canAdd: hasCue || doc.oscillations.length > 0,
    });
    updateSeqTransportWidgets();
    updateSeqLiveSub();
    refreshSeqStatus();
    updateWbTransport();
    setProjectBeatUi();
  }

  function renderSeqTriggerTableIfOpen() {
    // The sheet is rebuilt when opened; while it is open a cue edit must not drop its
    // rows (they come from the same `wbp().triggers` array), so only the bay refreshes.
  }

  function renderSeqJackBay() {
    const bay = $('#seqJackBay');
    if (!bay) return;
    bay.innerHTML = '';
    const rows = wbp().triggers || [];
    const maxCells = 6;
    rows.slice(0, maxCells).forEach((row, index) => {
      const cell = seqEl('div', 'pl-trg');
      if (row.passThrough) cell.classList.add('is-readonly');
      const raw = row.raw || {};
      const on = raw.on && typeof raw.on === 'object' ? raw.on : null;
      let src = '—';
      let act = row.summary || 'row';
      if (row.passThrough) {
        if (on && on.note !== undefined) src = `NOTE ${on.note}`;
        else if (on && on.cc !== undefined) src = `CC ${on.cc}`;
        else if (on && on.osc !== undefined) src = String(on.osc).toUpperCase();
        else if (on && on.audio !== undefined) src = 'AUDIO';
        else if (on) src = Object.keys(on).join('+').toUpperCase();
        if (raw.action !== undefined) {
          act = String(raw.action).toUpperCase();
          if (raw.action === 'goto' && raw.cue !== undefined) act += ` ${raw.cue}`;
          else if (raw.action === 'param' && raw.id !== undefined) act += ` ${raw.id}`;
          else if (raw.action === 'scene' && raw.scene !== undefined) act += ` ${raw.scene}`;
        }
      } else {
        src = `${row.kind.toUpperCase()} ${row.value}`;
        act = String(row.action).toUpperCase();
        if (row.action === 'goto' && row.cue !== '') act += ` ${row.cue}`;
      }
      const isOn = raw.on && raw.on.note !== undefined && String(raw.action || '') !== 'hold';
      if (isOn && !row.passThrough) cell.classList.add('is-on');
      cell.title = row.passThrough ? `read-only · ${row.summary || ''}` : (row.summary || '');
      // A `scene` row is the bay's fire button (#24): a hand fire needs ARM and a live run,
      // so the jack is marked only when both are there — the click never lies about what it
      // can do (an unarmed/unlive click answers on the status strip instead).
      const rawAction = raw && typeof raw === 'object' ? String(raw.action || '') : '';
      const sceneName = raw && typeof raw === 'object' && typeof raw.scene === 'string' ? raw.scene : '';
      if (rawAction === 'scene' && sceneName !== '') {
        cell.classList.add('is-fire');
        // The click is wired on every scene row (issue #73): a disarmed or not-live jack
        // answers on the status strip (`wbFireTrigger` names what is missing) instead of
        // swallowing the click — only the armed button look/role is gated by ARM + a run.
        cell.addEventListener('click', () => wbFireTrigger(index));
        if (wbp().trigArm && liveActive()) {
          cell.classList.add('is-armed');
          cell.setAttribute('role', 'button');
          cell.setAttribute('tabindex', '0');
          cell.setAttribute('aria-label', `Fire trigger row ${index + 1}: scene ${sceneName}`);
          cell.addEventListener('keydown', (e) => {
            if (e.key === 'Enter' || e.key === ' ') {
              e.preventDefault();
              wbFireTrigger(index);
            }
          });
          cell.title = `fire scene ${sceneName} into the live run · ${row.summary || ''}`;
        }
      }
      cell.append(
        seqEl('i', 'pl-jack'),
        seqEl('span', 'pl-trg-src', src),
        seqEl('span', 'pl-arr', '→'),
        seqEl('span', 'pl-trg-act', act)
      );
      bay.appendChild(cell);
    });
    const more = $('#seqTrigMore');
    if (more) {
      if (rows.length > maxCells) {
        more.hidden = false;
        more.textContent = `+${rows.length - maxCells} more rows · EDIT for the full map`;
      } else {
        more.hidden = true;
        more.textContent = '';
      }
    }
  }

  // ── jack bay: arm + fire (issue #24) ──────────────────────────────────────────────────
  // The bay is a live-desk gesture, not document data: ARM gates the click and a fire posts
  // the row into the running transport, which lands it on the run's quantise. A controller's
  // mapped note/CC still fires its row while the bay is disarmed — only the UI's own button
  // is gated ("a live CC binding stays live control").
  function toggleSeqTrigArm() {
    const arm = !wbp().trigArm;
    wbp().trigArm = arm;
    const btn = $('#seqTrigArm');
    if (btn) {
      btn.classList.toggle('is-on', arm);
      btn.setAttribute('aria-pressed', arm ? 'true' : 'false');
    }
    renderSeqJackBay();
    if (liveActive()) {
      invoke('live_arm', { armed: arm })
        .then((status) => {
          if (status && liveActive()) wbp().live = status;
        })
        .catch((err) => wbShowError(errText(err)));
    }
    wbMsg(arm ? 'jack bay armed — click a scene jack to fire it into the live run' : 'jack bay disarmed');
  }

  async function wbFireTrigger(index) {
    if (!liveActive()) {
      wbMsg('go live before firing a trigger row');
      return;
    }
    if (!wbp().trigArm) {
      wbMsg('arm the jack bay first (ARM)');
      return;
    }
    try {
      const status = await invoke('live_fire', { row: index });
      if (status) wbp().live = status;
      updateWbLiveUi();
      wbMsg(`fire row ${index + 1} sent to the live run`);
    } catch (err) {
      wbShowError(errText(err));
    }
  }

  // ── take recorder: explicit arm / record / disarm (issue #24) ─────────────────────────
  async function toggleWbRecord() {
    if (!liveActive()) {
      wbMsg('go live before recording a take');
      return;
    }
    const recording = Boolean(wbp().live && wbp().live.recording);
    try {
      const status = await invoke('live_record', { armed: !recording });
      if (status) wbp().live = status;
      if (!recording) {
        wbp().take = [];
        updateWbLiveUi();
        wbMsg('take armed — control moves are recorded until REC is released');
      } else {
        updateWbLiveUi();
        await loadLiveTake();
      }
    } catch (err) {
      wbShowError(errText(err));
    }
  }

  async function loadLiveTake() {
    try {
      const moves = await invoke('live_take');
      wbp().take = Array.isArray(moves) ? moves : [];
    } catch (err) {
      wbp().take = [];
      wbShowError(errText(err));
    }
    updateWbLiveUi();
    const moves = wbp().take || [];
    if (moves.length) wbMsg(`take: ${moves.length} moves — KEEP writes them into the show`);
    else wbMsg('take: no control moves were recorded');
  }

  // KEEP writes the take into the open `.owb` through the ordinary edit path
  // (`automationSet`), so it validates and saves like any other SEQ edit. Only a saved take
  // is cleared: a refused edit leaves the row up to retry.
  async function keepTake() {
    const moves = wbp().take || [];
    if (!moves.length) return;
    queueSeqEdit('take', () => [{ op: 'automationSet', moves }]);
    await waitSeqEdits();
    const doc = wbp().doc;
    const saved = Boolean(doc && Array.isArray(doc.automation) && doc.automation.length >= moves.length);
    if (saved) {
      wbp().take = [];
      wbMsg('take written into the show as automation');
    }
    updateWbLiveUi();
  }

  function discardTake() {
    wbp().take = [];
    updateWbLiveUi();
    wbMsg('take discarded');
  }

  function trigSheetOpen() {
    const el = $('#wbTriggers');
    return Boolean(el && !el.hidden);
  }

  function setTrigSheet(open) {
    const el = $('#wbTriggers');
    if (!el) return;
    if (!open) untrapSheet(el);
    el.hidden = !open;
    if (open) {
      renderTriggerRows();
      renderSeqJackBay();
      trapSheet(el);
    }
  }

  function selectCue(index) {
    const doc = wbp().doc;
    if (!doc || !doc.cues[index]) return;
    wbp().cue = index;
    wbp().page = Math.floor(index / SEQ_CUE_PAGE);
    updateSeqSelection(index, { force: true });
    seekBeat(Number(doc.cues[index].startBeat));
  }

  function stepWbCue(dir) {
    const doc = wbp().doc;
    if (!doc || !doc.cues.length) return;
    const cue = wbCueFor(wbp().beat);
    const idx = cue ? cue.index : wbp().cue;
    let next = idx + dir;
    if (next < 0) next = wbp().looping ? doc.cues.length - 1 : 0;
    if (next >= doc.cues.length) next = wbp().looping ? 0 : doc.cues.length - 1;
    if (next === idx) return;
    selectCue(next);
  }

  // One frame-coalesced write per control; one `project_save` batch in flight at a
  // time. Every op is validated by `owb_project` before the file is written; a refusal
  // leaves the file untouched and the widgets snap back to the document.
  function queueSeqEdit(key, build, opts = {}) {
    if (!wbp().doc) return;
    seqEdits.pending.set(key, { build, opts });
    if (!seqEdits.raf) {
      seqEdits.raf = requestAnimationFrame(() => {
        seqEdits.raf = 0;
        flushSeqEdits();
      });
    }
  }

  function waitSeqEdits() {
    return new Promise((resolve) => {
      const tick = () => {
        if (seqEdits.inflight || seqEdits.pending.size || seqEdits.raf) {
          setTimeout(tick, 20);
          return;
        }
        resolve();
      };
      tick();
    });
  }

  async function flushSeqEdits() {
    if (seqEdits.inflight || !seqEdits.pending.size) return;
    const doc = wbp().doc;
    if (!doc) return; // no document: no edit to send
    const first = seqEdits.pending.entries().next().value;
    const key = first[0];
    const item = first[1];
    seqEdits.pending.delete(key);
    let ops;
    try {
      ops = item.build();
    } catch (err) {
      wbShowError(errText(err));
      // The build threw for this item only: keep draining what is queued behind it.
      if (seqEdits.pending.size) flushSeqEdits();
      return;
    }
    if (!ops || !ops.length) {
      if (seqEdits.pending.size) flushSeqEdits();
      return;
    }
    const edits = { ops };
    if (wbp().dirty) {
      edits.bpm = clampWbBpm(wbp().bpm, doc.bpm);
      edits.looping = Boolean(wbp().looping);
      edits.triggers = (wbp().triggers || []).map(triggerDoc);
    }
    seqEdits.inflight = true;
    const gen = seqEdits.gen;
    // What this request carries (or left in the doc): fields that move while the request
    // is in flight must survive the reply (B10).
    const sentSig = {
      bpm: JSON.stringify(wbp().bpm),
      looping: JSON.stringify(wbp().looping),
      triggers: JSON.stringify((wbp().triggers || []).map(triggerDoc)),
    };
    try {
      const next = await invoke('project_save', { path: doc.path, edits });
      if (gen !== seqEdits.gen) return;
      const localNow = {
        bpm: wbp().bpm,
        looping: wbp().looping,
        triggers: wbp().triggers,
        sig: {
          bpm: JSON.stringify(wbp().bpm),
          looping: JSON.stringify(wbp().looping),
          triggers: JSON.stringify((wbp().triggers || []).map(triggerDoc)),
        },
      };
      applyProjectDoc(next, item.opts || {});
      const keptBpm = localNow.sig.bpm !== sentSig.bpm;
      const keptLoop = localNow.sig.looping !== sentSig.looping;
      const keptTrig = localNow.sig.triggers !== sentSig.triggers;
      if (keptBpm) wbp().bpm = localNow.bpm;
      if (keptLoop) wbp().looping = localNow.looping;
      if (keptTrig) wbp().triggers = localNow.triggers;
      if (keptBpm || keptLoop || keptTrig) {
        wbp().dirty = true;
        if (keptBpm || keptLoop) updateSeqTransportWidgets();
        if (keptTrig) renderTriggerRows();
        refreshSeqStatus();
      }
    } catch (err) {
      if (gen !== seqEdits.gen) return;
      // The file (and the open document) are unchanged: snap the widgets back first,
      // then leave the refusal on error banner + status strip (updateSeqDoc clears a
      // flash message, so the error goes on after the snap-back).
      updateSeqDoc();
      wbShowError(errText(err));
    } finally {
      seqEdits.inflight = false;
      if (seqEdits.pending.size) {
        if (seqEdits.raf) {
          cancelAnimationFrame(seqEdits.raf);
          seqEdits.raf = 0;
        }
        flushSeqEdits();
      }
    }
  }

  function applyProjectDoc(next, opts = {}) {
    const prevCue = wbp().cue;
    wbp().doc = next;
    wbp().dirty = false;
    wbp().statusFlash = '';
    if (wbp().statusFlashTimer) {
      clearTimeout(wbp().statusFlashTimer);
      wbp().statusFlashTimer = 0;
    }
    wbp().bpm = Number(next.bpm) || 120;
    wbp().looping = Boolean(next.looping);
    wbp().triggers = (next.triggers || []).map(parseTriggerRow);
    wbp().triggersKey = '';
    wbp().cueLengthBeats = next.cues.map((c) => Number(c.lengthBeats));
    let cue = typeof opts.select === 'function'
      ? opts.select(next)
      : (opts.cueIndex != null ? opts.cueIndex : prevCue);
    if (!Number.isFinite(Number(cue))) cue = prevCue;
    cue = Math.max(0, Math.min(next.cues.length - 1, Math.round(Number(cue))));
    wbp().cue = cue;
    wbp().page = Math.floor(cue / SEQ_CUE_PAGE);
    wbp().selCue = -1;
    wbp().metaCue = -1;
    wbp().sceneUiCue = -1;
    const total = Number(next.totalBeats) || 0;
    if (wbp().beat > total) wbp().beat = total;
    if (opts.seekToSelected && next.cues[cue]) {
      wbp().beat = Math.max(0, Math.min(total, Number(next.cues[cue].startBeat) || 0));
    }
    hideError();
    updateSeqDoc();
    if (opts.seekToSelected && next.cues[cue]) {
      seekBeat(Number(next.cues[cue].startBeat));
    } else {
      setProjectBeatUi();
    }
    updateWbLiveUi();
    if (state.workbench || (state.stage.active && state.stage.prev === 'show')) {
      renderProjectFrame(true);
    }
  }

  function seqValueText(id, spec, value) {
    const ent = seqUi.sceneKnobs[id] || seqUi.lookKnobs[id];
    const fmt = ent ? seqKnobFormat(id, ent.spec || spec) : (v) => String(v);
    const unit = seqKnobUnit(id);
    return `${fmt(value)}${unit ? ` ${unit}` : ''}`;
  }

  function onSeqCueTransitionInput(kind, value) {
    const doc = wbp().doc;
    if (!doc || !doc.cues[wbp().cue] || liveActive()) return;
    const index = wbp().cue;
    const kindIdx = kind === 'kind' ? Number(value) : (seqUi.kindSw ? seqUi.kindSw.getIndex() : 0);
    const easeIdx = kind === 'ease' ? Number(value) : (seqUi.easeSw ? seqUi.easeSw.getIndex() : 0);
    const nextKind = SEQ_KINDS[kindIdx] || 'cut';
    let beats = seqUi.beatsKnob ? Number(seqUi.beatsKnob.getValue()) : 0;
    // A cut stores no span; switching to blend/morph with a zero span seeds one beat so
    // the new transition is visible (the knob follows).
    if (nextKind !== 'cut' && !(beats > 0)) {
      beats = Math.min(1, Number(doc.cues[index].lengthBeats) || 1);
      if (seqUi.beatsKnob) seqUi.beatsKnob.setValue(beats, { raw: true });
    }
    if (nextKind === 'cut') beats = 0;
    if (kind === 'kind') seqShowLcd('KIND', nextKind.toUpperCase());
    else if (kind === 'ease') seqShowLcd('EASE', (SEQ_EASES[easeIdx] || 'linear').toUpperCase());
    else seqShowLcd('BEATS', Number(beats).toFixed(1));
    queueSeqEdit(`cueTransition:${index}`, () => {
      const d = wbp().doc;
      if (!d || !d.cues[index]) return [];
      return [{
        op: 'cueTransition',
        index,
        kind: nextKind,
        beats: Number(beats),
        ease: SEQ_EASES[easeIdx] || 'linear',
      }];
    });
  }

  function onSeqCueLenInput(value) {
    const doc = wbp().doc;
    if (!doc || !doc.cues[wbp().cue] || liveActive()) return;
    const index = wbp().cue;
    const beats = Number(value);
    seqShowLcd('LEN', `${beats.toFixed(1)} b`);
    queueSeqEdit(`cueLength:${index}`, () => {
      const d = wbp().doc;
      if (!d || !d.cues[index]) return [];
      return [{ op: 'cueLength', index, beats: Number(beats) }];
    });
  }

  function uniqueSeqSceneName(doc, cue) {
    const base = `${cue.resolvedOscillation || cue.oscillation || 'scene'}-scene`;
    const names = new Set((doc.scenes || []).map((s) => s.name));
    if (!names.has(base)) return base;
    let n = 2;
    while (names.has(`${base}-${n}`)) n += 1;
    return `${base}-${n}`;
  }

  function onSeqSceneParamInput(id, value) {
    const doc = wbp().doc;
    if (!doc || !doc.cues[wbp().cue] || liveActive()) return;
    const index = wbp().cue;
    const ent = seqUi.sceneKnobs[id];
    const spec = ent ? ent.spec : paramSpecs.get(id);
    const v = Number(Number(value).toFixed(4));
    seqShowLcd(spec ? spec.label.toUpperCase() : id.toUpperCase(), seqValueText(id, spec, v));
    queueSeqEdit(`sceneParam:${index}:${id}`, () => {
      const d = wbp().doc;
      if (!d || !d.cues[index]) return [];
      const cue = d.cues[index];
      let sceneName = cue.scene;
      const ops = [];
      if (!sceneName) {
        sceneName = uniqueSeqSceneName(d, cue);
        ops.push({
          op: 'sceneEnsure',
          name: sceneName,
          oscillation: cue.resolvedOscillation || cue.oscillation || null,
        });
        ops.push({ op: 'cueScene', index, scene: sceneName });
      }
      ops.push({ op: 'sceneParam', name: sceneName, id, value: v });
      return ops;
    });
  }

  function onSeqLookInput(id, value) {
    const doc = wbp().doc;
    if (!doc || !doc.cues[wbp().cue] || liveActive()) return;
    const ent = seqUi.lookKnobs[id];
    const spec = ent ? ent.spec : paramSpecs.get(id);
    const index = wbp().cue;
    const v = Number(Number(value).toFixed(4));
    seqShowLcd(spec ? spec.label.toUpperCase() : id.toUpperCase(), seqValueText(id, spec, v));
    const cue = doc.cues[index];
    if (cue && cue.scene) {
      const field = { 'look.exposure': 'exposure', 'look.bloom': 'bloom', 'look.halo': 'halo', 'look.persistence': 'slowFrac' }[id];
      if (!field) return;
      queueSeqEdit(`sceneLook:${index}:${id}`, () => {
        const d = wbp().doc;
        const c = d && d.cues[index];
        if (!c || !c.scene) return [];
        return [{ op: 'sceneLook', name: c.scene, look: { [field]: v } }];
      });
      return;
    }
    // Cue with no scene: the look is a preview-only, document-level edit (the cue's
    // values come from the registry / oscillation; a scene is only created by the
    // Scene Signal knobs). It rides the project request's look override fields.
    const key = id.slice('look.'.length);
    const ov = wbp().sceneOverrides[index] || (wbp().sceneOverrides[index] = {});
    ov[key] = v;
    if (spec) queueParamWrite(spec, v, { moving: true, source: 'knob' });
    renderProjectFrame(true);
  }

  // ── trigger map (document shape in, document shape out) ───────────────
  const TRIGGER_ACTIONS = ['next', 'prev', 'goto', 'hold', 'resume'];

  function deepCopyJson(value) {
    return value === undefined ? undefined : JSON.parse(JSON.stringify(value));
  }

  // Readable summary of a trigger's raw document shape (for read-only pass-through rows).
  function triggerSummary(trigger) {
    if (!trigger || typeof trigger !== 'object') return String(trigger);
    const parts = [];
    const on = trigger.on;
    if (on && typeof on === 'object') {
      if (on.note !== undefined) parts.push(`note ${on.note}`);
      else if (on.cc !== undefined) parts.push(`cc ${on.cc}${on.value !== undefined ? ` value ${on.value}` : ''}`);
      else if (on.osc !== undefined) parts.push(`osc ${on.osc}`);
      else if (on.audio !== undefined) parts.push(`audio ${JSON.stringify(on.audio)}`);
      else parts.push(`on ${JSON.stringify(on)}`);
    } else if (on !== undefined) {
      parts.push(`on ${JSON.stringify(on)}`);
    }
    if (trigger.action !== undefined) parts.push(String(trigger.action));
    for (const k of Object.keys(trigger)) {
      if (k === 'on' || k === 'action') continue;
      parts.push(`${k} ${JSON.stringify(trigger[k])}`);
    }
    return parts.join(' · ');
  }

  // A row is editable only when its `on` is a plain note or plain cc (no crossing value)
  // and its action is a playhead verb, with no sibling keys (`quantise`, `scene`, `id`,
  // `value`, `range`, `curve`, `cue` outside goto). Everything else is a pass-through
  // row kept byte-semantically identical on Save (J1/C1).
  function parseTriggerRow(trigger) {
    const raw = trigger && typeof trigger === 'object' && !Array.isArray(trigger)
      ? deepCopyJson(trigger)
      : null;
    const row = {
      raw,
      passThrough: true,
      kind: 'note',
      value: 0,
      action: 'next',
      cue: '',
      cueKind: 'index',
      summary: triggerSummary(trigger),
    };
    if (!raw) return row;
    const on = raw.on;
    const onKeys = on && typeof on === 'object' && !Array.isArray(on) ? Object.keys(on) : [];
    const plainOn = onKeys.length === 1 && (onKeys[0] === 'note' || onKeys[0] === 'cc');
    const action = String(raw.action);
    const actionOk = TRIGGER_ACTIONS.includes(action);
    const extra = Object.keys(raw).filter((k) => {
      if (k === 'on' || k === 'action') return false;
      if (k === 'cue' && action === 'goto') return false;
      return true;
    });
    if (plainOn && actionOk && extra.length === 0) {
      const kind = onKeys[0] === 'cc' ? 'cc' : 'note';
      const rawVal = kind === 'cc' ? on.cc : on.note;
      if (Number.isFinite(Number(rawVal))) {
        row.passThrough = false;
        row.kind = kind;
        row.value = Number(rawVal);
        row.action = action;
        row.cueKind = typeof raw.cue === 'string' ? 'name' : 'index';
        row.cue = raw.cue !== undefined && raw.cue !== null ? String(raw.cue) : '';
      }
    }
    return row;
  }

  function triggerDoc(row) {
    if (row.passThrough) return deepCopyJson(row.raw);
    const value = Math.max(0, Math.min(127, Math.round(Number(row.value) || 0)));
    // Start from the original row when there is one so unknown sibling keys survive;
    // overlay only the fields the table edits.
    const out = row.raw && typeof row.raw === 'object' ? deepCopyJson(row.raw) : {};
    out.on = row.kind === 'cc' ? { cc: value } : { note: value };
    out.action = row.action;
    if (row.action === 'goto') {
      const rawCue = String(row.cue || '').trim();
      if (row.cueKind === 'name' && rawCue !== '') out.cue = rawCue;
      else out.cue = rawCue !== '' && Number.isFinite(Number(rawCue)) ? Number(rawCue) : 0;
    } else if (Object.prototype.hasOwnProperty.call(out, 'cue')) {
      delete out.cue;
    }
    return out;
  }

  function makeTriggerFireButton(index, row) {
    const fire = document.createElement('button');
    fire.type = 'button';
    fire.id = `wbTrigFire-${index}`;
    fire.className = 'btn tiny ghost';
    const target = row.action === 'goto' && row.cue ? ` ${row.cue}` : '';
    fire.textContent = row.passThrough
      ? `fire ${index} · ${row.summary || 'row'}`
      : `fire ${index} · ${row.kind} ${row.value} → ${row.action}${target}`;
    fire.title = 'Fire this row at the current beat (backend hook for #31)';
    fire.addEventListener('click', () => fireTrigger(index));
    return fire;
  }

  function renderTriggerRows() {
    const tbody = $('#wbTrigTable tbody');
    if (!tbody) return;
    tbody.innerHTML = '';
    const rows = wbp().triggers;
    setText('#wbTrigTag', `${rows.length} rows`);
    const fireRoot = $('#wbDevFire');
    if (fireRoot) fireRoot.innerHTML = '';
    setText('#wbTrigFireTag', `${rows.length} rows`);
    rows.forEach((row, i) => {
      const tr = document.createElement('tr');

      if (row.passThrough) {
        tr.classList.add('wb-trig-readonly');
        tr.title = row.summary || '';
        const tdRaw = document.createElement('td');
        tdRaw.colSpan = 4;
        const summary = document.createElement('input');
        summary.type = 'text';
        summary.className = 'sd-tin wb-trig-raw';
        summary.disabled = true;
        summary.setAttribute('aria-label', `Row ${i + 1} raw trigger (read-only)`);
        summary.value = row.summary || '';
        summary.title = JSON.stringify(row.raw);
        tdRaw.appendChild(summary);
        const note = document.createElement('span');
        note.className = 'wb-trig-note sd-trig-note';
        note.textContent = 'read-only · kept as-is on save';
        tdRaw.appendChild(note);

        const tdBtn = document.createElement('td');
        tdBtn.className = 'wb-row-actions';
        const del = document.createElement('button');
        del.type = 'button';
        del.className = 'pl-key pl-key--sm sd-del';
        del.textContent = '×';
        del.title = 'Remove this row';
        del.setAttribute('aria-label', `Remove trigger row ${i + 1}`);
        del.addEventListener('click', () => {
          rows.splice(i, 1);
          wbMarkDirty();
          renderTriggerRows();
        });
        tdBtn.appendChild(del);

        if (fireRoot) fireRoot.appendChild(makeTriggerFireButton(i, row));

        tr.append(tdRaw, tdBtn);
        tbody.appendChild(tr);
        return;
      }

      const tdOn = document.createElement('td');
      const selOn = document.createElement('select');
      selOn.className = 'sd-tsel sd-tsel--on';
      for (const k of ['note', 'cc']) {
        const opt = document.createElement('option');
        opt.value = k;
        opt.textContent = k.toUpperCase();
        selOn.appendChild(opt);
      }
      selOn.value = row.kind;
      selOn.setAttribute('aria-label', `Row ${i + 1} trigger source`);
      selOn.addEventListener('change', () => {
        rows[i].kind = selOn.value;
        wbMarkDirty();
      });
      tdOn.appendChild(selOn);

      const tdVal = document.createElement('td');
      const inVal = document.createElement('input');
      inVal.type = 'number';
      inVal.min = '0';
      inVal.max = '127';
      inVal.step = '1';
      inVal.className = 'sd-tin sd-tin--num';
      inVal.setAttribute('aria-label', `Row ${i + 1} trigger value (0–127)`);
      inVal.value = String(row.value);
      inVal.addEventListener('input', () => {
        rows[i].value = Number(inVal.value);
        wbMarkDirty();
      });
      tdVal.appendChild(inVal);

      const tdAct = document.createElement('td');
      const selAct = document.createElement('select');
      selAct.className = 'sd-tsel sd-tsel--act';
      for (const a of TRIGGER_ACTIONS) {
        const opt = document.createElement('option');
        opt.value = a;
        opt.textContent = a;
        selAct.appendChild(opt);
      }
      selAct.value = row.action;
      selAct.setAttribute('aria-label', `Row ${i + 1} trigger action`);
      tdAct.appendChild(selAct);

      const tdCue = document.createElement('td');
      const inCue = document.createElement('input');
      inCue.type = 'text';
      inCue.className = 'sd-tin sd-tin--target';
      inCue.setAttribute('aria-label', `Row ${i + 1} action target`);
      inCue.placeholder = 'idx/name';
      inCue.value = row.cue;
      inCue.disabled = row.action !== 'goto';
      inCue.addEventListener('input', () => {
        rows[i].cue = inCue.value;
        rows[i].cueKind = /^\d+$/.test(inCue.value.trim()) ? 'index' : 'name';
        wbMarkDirty();
      });
      tdCue.appendChild(inCue);
      selAct.addEventListener('change', () => {
        rows[i].action = selAct.value;
        inCue.disabled = rows[i].action !== 'goto';
        wbMarkDirty();
      });

      const tdBtn = document.createElement('td');
      tdBtn.className = 'wb-row-actions';
      const del = document.createElement('button');
      del.type = 'button';
      del.className = 'pl-key pl-key--sm sd-del';
      del.textContent = '×';
      del.title = 'Remove this row';
      del.addEventListener('click', () => {
        rows.splice(i, 1);
        wbMarkDirty();
        renderTriggerRows();
      });
      tdBtn.append(del);

      // Per-row Fire buttons live in the developer drawer (D); the row itself
      // keeps only its edit controls. Their DOM ids are `wbTrigFire-<i>`.
      if (fireRoot) fireRoot.appendChild(makeTriggerFireButton(i, row));

      tr.append(tdOn, tdVal, tdAct, tdCue, tdBtn);
      tbody.appendChild(tr);
    });
    renderSeqJackBay();
  }

  async function fireTrigger(index) {
    const row = wbp().triggers[index];
    if (!row) return;
    try {
      const out = await invoke('project_trigger', {
        beat: wbp().beat,
        trigger: triggerDoc(row),
      });
      hideError();
      if (out.kind === 'play' && Number.isFinite(Number(out.beat))) {
        wbMsg(`trigger ${index}: ${row.action} → beat ${Number(out.beat).toFixed(2)} (cue ${(Number(out.cueIndex) || 0) + 1})`);
        seekBeat(Number(out.beat));
      } else {
        wbMsg(`trigger ${index}: ${out.kind} at beat ${wbp().beat.toFixed(2)}`);
      }
    } catch (err) {
      // A backend refusal (e.g. scene/param rows are not playhead actions) stays visible,
      // no crash (J1).
      wbShowError(errText(err));
    }
  }

  // ── files ─────────────────────────────────────────────────────────────
  async function wbLoad(path) {
    if (!confirmDiscard()) return false;
    if (liveActive()) await wbLiveStop(false);
    // A newly opened document has no run of its own yet (#110): drop the old snapshot.
    wbp().liveGen += 1;
    wbp().live = null;
    // Drop queued cue-field edits from the previous document and invalidate any reply
    // still in flight (a save of the old document must not apply to the new one).
    seqEdits.gen += 1;
    seqEdits.pending.clear();
    if (seqEdits.raf) {
      cancelAnimationFrame(seqEdits.raf);
      seqEdits.raf = 0;
    }
    const doc = await invoke('project_open', { path });
    adoptWbDoc(doc);
    wbMsg(`opened ${doc.path} — ${doc.cues.length} cues, ${doc.totalBeats} beats`);
    await renderProjectFrame(true);
    wbRefreshLiveInputs();
    return true;
  }

  // Install `doc` as the open SEQ document: reset the transport, selection, dirty and
  // error state the way OPEN does. Shared by `wbLoad` and the untitled draft
  // (`ensureWbDraft`): both start with no frame on the screen.
  function adoptWbDoc(doc) {
    wbp().doc = doc;
    // A new document: whatever oscillation the Rack was bound to belongs to the old one.
    state.rackOsc = null;
    clearRackOrigin();
    wbp().beat = 0;
    wbp().cue = 0;
    wbp().page = 0;
    wbp().selCue = -1;
    wbp().playing = false;
    wbp().queuedReset = false;
    wbp().dirty = false;
    wbp().bpm = Number(doc.bpm) || 120;
    wbp().looping = Boolean(doc.looping);
    wbp().triggers = (doc.triggers || []).map(parseTriggerRow);
    wbp().triggersKey = '';
    wbp().rulerKey = '';
    wbp().sceneOverrides = {};
    wbp().sceneUiCue = -1;
    wbp().metaCue = -1;
    wbp().statusFlash = '';
    if (wbp().statusFlashTimer) {
      clearTimeout(wbp().statusFlashTimer);
      wbp().statusFlashTimer = 0;
    }
    const screen = $('#wbScreen');
    if (screen) {
      screen.classList.remove('has-frame');
      screen.classList.add('raw-mode');
    }
    hideError();
    updateSeqDoc();
    updateWbLiveUi();
  }

  // SEQ opens on an untitled, empty `.owb` (`project_new`) when no document is open: the
  // cue field is live (`+ OSC` / `IMPORT .osc` add the first oscillation and its cue),
  // the edits land in memory on the empty path, and SAVE picks a path and writes the
  // first file. A no-op when a document is already open or opening.
  let wbDraftPending = null;
  async function ensureWbDraft() {
    if (wbp().doc) return;
    if (wbDraftPending) return wbDraftPending;
    wbDraftPending = (async () => {
      try {
        const doc = await invoke('project_new');
        // A real OPEN (or a reply for a document that landed meanwhile) wins.
        if (wbp().doc) return;
        wbp().liveGen += 1;
        wbp().live = null;
        seqEdits.gen += 1;
        seqEdits.pending.clear();
        if (seqEdits.raf) {
          cancelAnimationFrame(seqEdits.raf);
          seqEdits.raf = 0;
        }
        adoptWbDoc(doc);
        if (state.workbench) {
          updateSeqDoc();
          renderProjectFrame(true);
        }
      } catch (err) {
        wbShowError(errText(err));
      } finally {
        wbDraftPending = null;
      }
    })();
    return wbDraftPending;
  }

  function clampWbBpm(value, fallback) {
    const raw = String(value == null ? '' : value).trim();
    const n = raw === '' ? NaN : Number(raw);
    const base = Number.isFinite(n) ? n : Number(fallback);
    if (!Number.isFinite(base)) return 120;
    return Math.max(20, Math.min(300, base));
  }

  async function wbSave() {
    // Any queued cue-field write lands first so Save never races a batch to the file.
    await waitSeqEdits();
    const doc = wbp().doc;
    if (!doc) {
      wbMsg('no project open');
      return false;
    }
    if (!doc.cues.length) {
      // An empty project is never written (the backend refuses it too): the draft's
      // first cue comes from `+ OSC` / `IMPORT .osc`.
      wbMsg('nothing to save yet — + OSC or IMPORT .osc adds the first cue');
      return false;
    }
    try {
      let target = doc.path;
      if (!target) {
        target = await invoke('pick_save_path', { defaultName: `${doc.name}.owb`, extension: 'owb' });
        if (!target) return false;
      }
      const ext = sourceExt(target);
      if (ext === 'json' || ext === 'owbproj' || ext === 'osc') {
        wbShowError('Refusing to save a .owb project over a graph JSON or .osc path');
        return false;
      }
      const bpm = clampWbBpm(wbp().bpm, doc.bpm);
      wbp().bpm = bpm;
      if (seqUi.bpmKnob) seqUi.bpmKnob.setValue(bpm, { raw: true });
      // Cue lengths name every cue in order (project_save validates the count).
      const cueLengthBeats = doc.cues.map((cue) => Number(cue.lengthBeats));
      const edits = {
        bpm,
        looping: Boolean(wbp().looping),
        cueLengthBeats,
        triggers: (wbp().triggers || []).map(triggerDoc),
      };
      const next = await invoke('project_save', { path: target, edits });
      applyProjectDoc(next, { cueIndex: wbp().cue });
      wbMsg(`saved ${next.path} — bpm ${next.bpm}, ${next.cues.length} cues, ${next.triggers.length} trigger rows`);
      return true;
    } catch (err) {
      wbShowError(errText(err));
      return false;
    }
  }

  // ── Stage surface: full-bleed tube on the M1 ground, over the current surface ──
  // No bezel chrome, no top bar, no status bar: `#stageView` is the plate ground with
  // the tube (charcoal bezel + glass, centred), the HUD chip row bottom-left (auto-fade
  // 5 s, H toggles) and the key hints bottom-right. Stage is an extra target of the
  // preview worker: the frame the preview thread pushes is painted to `#stageCanvas`
  // at the raster's intrinsic size; CSS contain-fits it in the glass. A failed render
  // keeps the last frame on the glass and shows the red error badge.
  function enterStage(prev) {
    if (state.stage.active) return;
    const from = prev || (state.workbench ? 'show' : 'rack');
    state.stage.prev = from;
    state.stage.active = true;
    state.stage.hudOn = true;
    state.stage.lastInput = performance.now();
    state.stage.frameTimes = [];
    state.stage.fps = 0;
    state.stage.fullscreen = false;
    // Entered from SEQ: the SEQ preview continues on the Stage. Entered from Rack:
    // the Rack is the source — keep its playback running and keep presenting every
    // Rack render below; only a SEQ-Stage stops the (hidden) Rack loop.
    if (from === 'show' && state.playing) stopPlay(false);
    const app = $('#app');
    if (app) app.classList.add('stage-on');
    const view = $('#stageView');
    if (view) view.hidden = false;
    pv.stageActive = true;
    ensureCanvasRegistered('stage');
    clearStageCanvas();
    hideStageError();
    const hud = $('#stageHud');
    if (hud) hud.classList.remove('faded');
    updateStageHud();
    if (from === 'rack') {
      if (!state.booted) {
        showStageError('Stage is waiting for the core to finish booting');
      } else if (!state.customGraph && (!sourceChosen() || (state.sourceMode === 'text' && String(state.text || '').trim() === ''))) {
        showStageError('No source in the Rack — type text or choose a file to preview on Stage');
      } else {
        // Render the Rack's current frame now; playback (if running) keeps following
        // because the Stage canvas is a target of every preview frame.
        renderNow();
      }
    } else if (wbp().doc) {
      renderProjectFrame(true);
    } else {
      showStageError('Open a .owb to play on Stage');
    }
    if (!state.stage.raf) state.stage.raf = requestAnimationFrame(stageLoop);
  }

  function exitStage() {
    if (!state.stage.active) return;
    state.stage.active = false;
    if (state.stage.raf) {
      cancelAnimationFrame(state.stage.raf);
      state.stage.raf = 0;
    }
    // Clear the stage bitmap only on exit: a failed render keeps the last good frame.
    pv.stageActive = false;
    // The Stage flag rides the preview snapshot; push it off so a running preview
    // thread stops forwarding frames to the NDI output without waiting for the next
    // render (the surface restore below re-renders anyway).
    if (pv.active && pv.surface) {
      try {
        const snap = buildPreviewSnapshot(pv.surface, false);
        if (snap) queuePreviewUpdate(snap);
      } catch (err) {
        // Best effort: the surface restore below rebuilds the snapshot.
      }
    }
    clearStageCanvas();
    hideStageError();
    const view = $('#stageView');
    if (view) view.hidden = true;
    const app = $('#app');
    if (app) app.classList.remove('stage-on');
    state.stage.frameTimes = [];
    state.stage.fps = 0;
    if (state.stage.fullscreen) {
      state.stage.fullscreen = false;
      invoke('set_fullscreen', { fullscreen: false }).catch(() => {});
    }
    if (document.fullscreenElement && document.exitFullscreen) {
      const p = document.exitFullscreen();
      if (p && p.catch) p.catch(() => {});
    }
    // Restore the surface the Stage was entered from and its chrome.
    if (state.stage.prev === 'show' && !state.workbench) setWorkbench(true);
    else if (state.stage.prev === 'rack' && state.workbench) setWorkbench(false);
  }

  function stageLoop() {
    if (!state.stage.active) {
      state.stage.raf = 0;
      return;
    }
    const now = performance.now();
    const hud = $('#stageHud');
    if (hud) {
      const idle = now - state.stage.lastInput > 5000;
      hud.classList.toggle('faded', !state.stage.hudOn || idle);
    }
    const times = state.stage.frameTimes;
    const last = times.length ? times[times.length - 1] : 0;
    const stale = !last || now - last > 1500;
    // No frames flowing (paused preview): show the scope's frame rate rather than a
    // bare dash — the tube still refreshes at the scope rate.
    const shown = state.lastShown || state.lastResp || null;
    const scopeHz = Number(shown && shown.scopeFps) || 60;
    const liveFps = times.length >= 2 && !stale && state.stage.fps > 0 ? state.stage.fps : scopeHz;
    setText('#stageFps', `${Math.round(liveFps)} FPS`);
    state.stage.raf = requestAnimationFrame(stageLoop);
  }

  // Any key or pointer motion brings the HUD back and restarts the 5 s fade.
  function noteStageInput() {
    if (!state.stage.active) return;
    state.stage.hudOn = true;
    state.stage.lastInput = performance.now();
    const hud = $('#stageHud');
    if (hud) hud.classList.remove('faded');
  }

  function toggleStageHud() {
    state.stage.hudOn = !state.stage.hudOn;
    state.stage.lastInput = performance.now();
    const hud = $('#stageHud');
    if (hud) hud.classList.toggle('faded', !state.stage.hudOn);
  }

  // The live mix mute state the Stage HUD reflects: the Rack document's monitor mute
  // on a Rack Stage, any muted oscillation on a SEQ Stage (same rule as the SEQ badge).
  function stageMixMuted() {
    if (state.stage.prev === 'rack') return Boolean(state.mix && state.mix.mute);
    const doc = wbp().doc;
    return Boolean(doc && (doc.oscillations || []).some((o) => o.mix && o.mix.mute));
  }

  // HUD chip: live dot, scene → transition/next cue, beat, bar, quantise mode, fps
  // (fps is written by stageLoop); the mute tag follows the live mix; the nameplate
  // chip and the chin legends carry the current scene/raster facts.
  function updateStageHud() {
    if (!state.stage.active) return;
    const res = Math.max(1, Math.round(Number(state.preview.res) || 512));
    const muted = stageMixMuted();
    const muteTag = $('#stageMuteTag');
    if (muteTag) {
      muteTag.hidden = !muted;
      muteTag.classList.toggle('is-on', muted);
    }
    setText('#stageMuteText', 'MUTED');
    setText('#stageBezelLegend', `OWB 2400 · P31 PHOSPHOR · ${res}² RASTER`);
    const shown = state.lastShown || state.lastResp || null;
    const scopeHz = Number(shown && shown.scopeFps) || 60;
    if (state.stage.prev === 'rack') {
      // Rack full-screen tube: the HUD carries the Rack source and frame, not the
      // SEQ timeline.
      const liveEl = $('#stageLive');
      if (liveEl) {
        if (liveEl.textContent !== '● LIVE') liveEl.textContent = '● LIVE';
        liveEl.classList.toggle('on', state.playing);
      }
      const src = sourceLabel();
      setText('#stageTagScene', `RACK · ${src}`.toUpperCase());
      setText('#stageCue', src);
      const total = Math.max(1, Number(state.motion.loop) || 120);
      const frame = String(state.frame).padStart(3, '0');
      setText('#stageBeat', `FRAME ${frame} / ${total - 1}`);
      const loopSec = (total * sampleBudget()) / 96000;
      setText('#stageBar', `LOOP ${loopSec.toFixed(2)} S`);
      setText('#stageQuant', 'Q —');
      setText('#stageChinL', `${src} · FRAME ${frame} / ${total - 1}`.toUpperCase());
      const profile = String(state.preview.profile || 'ideal-dc').toUpperCase();
      setText('#stageChinR', `${res}² · ${profile} · ${scopeHz.toFixed(2)} HZ SCOPE`);
      return;
    }
    const doc = wbp().doc;
    const meta = wbp().meta;
    const beat = Number(meta ? meta.beat : wbp().beat);
    const b = Number.isFinite(beat) ? beat : 0;
    const total = Number(meta ? meta.totalBeats : (doc ? doc.totalBeats : 0)) || 0;
    const live = liveActive();
    const liveEl = $('#stageLive');
    if (liveEl) {
      if (liveEl.textContent !== '● LIVE') liveEl.textContent = '● LIVE';
      liveEl.classList.toggle('on', live);
    }
    const cue = doc ? wbCueFor(b) : null;
    const cues = doc ? doc.cues : [];
    const curName = cue ? cueLabel(cue) : '—';
    const nextName = cue && cue.index + 1 < cues.length ? cueLabel(cues[cue.index + 1]) : '—';
    setText('#stageCue', `${curName} → ${nextName}`);
    setText('#stageTagScene', cue ? `SCENE ${seqPad2(cue.index + 1)} ${curName}`.toUpperCase() : 'NO PROJECT');
    setText('#stageBeat', `BEAT ${b.toFixed(2)}`);
    // Same meter as the SEQ readout (doc.meter, e.g. 3/4), not a hardcoded 4 beats a bar.
    const stMeter = doc && Array.isArray(doc.meter) && Number(doc.meter[0]) > 0 ? doc.meter : [4, 4];
    const stBarLen = Number(stMeter[0]) || 4;
    const bars = Math.max(1, Math.ceil(total / stBarLen));
    const bBar = total > 0 ? Math.min(b, Math.max(0, total - 1e-6)) : b;
    const barNo = Math.min(bars, Math.floor(bBar / stBarLen) + 1);
    const inBar = bBar - (barNo - 1) * stBarLen;
    setText('#stageBar', `BAR ${barNo}.${Math.floor(inBar) + 1} / ${bars}`);
    const quantEl = $('#wbQuantise');
    const liveQ = wbp().live && wbp().live.running ? wbp().live.quantise : null;
    const q = liveQ || (quantEl ? quantEl.value : 'now');
    setText('#stageQuant', `Q ${q}`);
    const profile = String((cue && cue.profile) || state.preview.profile || 'ideal-dc').toUpperCase();
    setText('#stageChinL', cue ? `SCENE ${seqPad2(cue.index + 1)} · ${curName} · BEAT ${b.toFixed(2)}`.toUpperCase() : 'SCENE —');
    setText('#stageChinR', `${res}² · ${profile} · ${scopeHz.toFixed(2)} HZ SCOPE`);
  }

  function showStageError(msg) {
    if (!state.stage.active) return;
    const el = $('#stageErr');
    if (!el) return;
    el.hidden = false;
    el.textContent = String(msg || 'render failed');
  }

  function hideStageError() {
    const el = $('#stageErr');
    if (el) el.hidden = true;
  }

  // Window fullscreen: the `set_fullscreen` command flips the Tauri window itself
  // (the WebView Fullscreen API only fills the webview). Without the command — a
  // bridge that cannot reach the window, or a refused call — fall back to the
  // document fullscreen API so the key still does something in every host.
  async function setStageFullscreen(on) {
    const want = Boolean(on);
    try {
      const res = await invoke('set_fullscreen', { fullscreen: want });
      state.stage.fullscreen = typeof res === 'boolean' ? res : want;
      return;
    } catch (err) {
      // fall through to the WebView Fullscreen API
    }
    try {
      if (want) {
        if (!document.fullscreenElement && document.documentElement.requestFullscreen) {
          const p = document.documentElement.requestFullscreen();
          if (p && p.catch) p.catch((err) => showStageError(`fullscreen: ${errText(err)}`));
        }
      } else if (document.fullscreenElement && document.exitFullscreen) {
        const p = document.exitFullscreen();
        if (p && p.catch) p.catch(() => {});
      }
      state.stage.fullscreen = want;
    } catch (err) {
      showStageError(`fullscreen: ${errText(err)}`);
    }
  }

  function toggleStageFullscreen() {
    const on = Boolean(state.stage.fullscreen || document.fullscreenElement);
    setStageFullscreen(!on);
  }

  // Prev/next cue in Stage: snaps to the cue boundary (its start beat).
  function stageStepCue(dir) {
    const doc = wbp().doc;
    if (!doc || !doc.cues.length) return;
    const cue = wbCueFor(wbp().beat);
    const idx = cue ? cue.index : 0;
    let next = idx + dir;
    if (next < 0) next = wbp().looping ? doc.cues.length - 1 : 0;
    if (next >= doc.cues.length) next = wbp().looping ? 0 : doc.cues.length - 1;
    if (next === idx) return;
    selectCue(next);
  }

  function stageJumpCue(index) {
    const doc = wbp().doc;
    if (!doc || !doc.cues[index]) return;
    selectCue(index);
  }

  function wireWorkbench() {
    $('#wbStage').addEventListener('click', () => enterStage('show'));
    $('#stageView').addEventListener('mousemove', () => {
      if (state.stage.active) noteStageInput();
    });
    $('#wbSaveTrig').addEventListener('click', wbSave);
    $('#wbPlay').addEventListener('click', wbTogglePlay);
    $('#wbRewind').addEventListener('click', () => seekBeat(0));
    $('#wbPrev').addEventListener('click', () => stepWbCue(-1));
    $('#wbNext').addEventListener('click', () => stepWbCue(1));
    $('#wbLiveStart').addEventListener('click', wbLiveStart);
    $('#wbLiveStop').addEventListener('click', () => wbLiveStop(true));
    $('#wbRefreshPorts').addEventListener('click', wbRefreshLiveInputs);

    // Trigger map sheet (the jack bay is the visual summary; the sheet edits rows).
    $('#seqTrigArm').addEventListener('click', toggleSeqTrigArm);
    $('#wbRecKey').addEventListener('click', toggleWbRecord);
    $('#wbTakeKeep').addEventListener('click', keepTake);
    $('#wbTakeDiscard').addEventListener('click', discardTake);
    $('#seqTrigEdit').addEventListener('click', () => setTrigSheet(true));
    $('#seqTrigClose').addEventListener('click', () => setTrigSheet(false));
    const sheet = $('#wbTriggers');
    sheet.addEventListener('click', (e) => {
      if (e.target === sheet) setTrigSheet(false);
    });
    $('#wbAddTrigger').addEventListener('click', () => {
      if (!wbp().doc) return; // no project: no row, no dirty, no discard prompt (B36)
      wbp().triggers.push({
        raw: undefined, passThrough: false, kind: 'note', value: 60, action: 'next', cue: '', cueKind: 'index', summary: '',
      });
      wbMarkDirty();
      renderTriggerRows();
    });

    // Cue field: add / delete / reorder (one validated project_save batch each).
    $('#seqCueAdd').addEventListener('click', () => {
      const doc = wbp().doc;
      if (!doc) return;
      // The empty draft has no cue to copy: `+ CUE` appends one on the first oscillation
      // (`+ OSC` / `IMPORT .osc` normally add the oscillation and a cue together).
      const empty = !doc.cues.length;
      if (empty && !doc.oscillations.length) return;
      const at = Math.max(0, Math.min(doc.cues.length - 1, wbp().cue));
      const source = empty ? null : doc.cues[at];
      const osc = source
        ? (source.resolvedOscillation || source.oscillation || '')
        : (doc.oscillations[0] && (doc.oscillations[0].name || '')) || '';
      if (!osc) return;
      queueSeqEdit('structure:add', () => {
        const d = wbp().doc;
        if (!d) return [];
        const after = d.cues.length ? Math.max(0, Math.min(d.cues.length - 1, at)) : null;
        return [{
          op: 'cueAdd',
          after,
          oscillation: osc,
          scene: null,
          lengthBeats: 4,
          transition: { kind: 'cut', beats: 0, ease: 'linear' },
        }];
      }, {
        select: (next) => Math.max(0, Math.min(next.cues.length - 1, empty ? 0 : at + 1)),
        seekToSelected: true,
      });
    });

    // + OSC / IMPORT .osc: add an oscillation to the open project (oscAdd), plus a cue
    // that plays it after the selected cue — one validated project_save batch. `+ OSC`
    // snapshots the Rack's current instrument; `IMPORT .osc` takes an `.osc` document.
    // The name is made unique in the project first (the backend refuses a duplicate).
    const addOscAndCue = (osc) => {
      const doc = wbp().doc;
      if (!doc || !osc) return;
      const at = Math.max(0, Math.min(doc.cues.length - 1, wbp().cue));
      queueSeqEdit('structure:oscAdd', () => {
        const d = wbp().doc;
        if (!d) return [];
        // An empty draft appends (`after: null`): it has no cue to insert after.
        const after = d.cues.length ? Math.max(0, Math.min(d.cues.length - 1, at)) : null;
        return [
          { op: 'oscAdd', oscillation: osc },
          {
            op: 'cueAdd',
            after,
            oscillation: osc.name,
            scene: null,
            lengthBeats: 4,
            transition: { kind: 'cut', beats: 0, ease: 'linear' },
          },
        ];
      }, {
        select: (next) => Math.max(0, Math.min(next.cues.length - 1, doc.cues.length ? at + 1 : 0)),
        seekToSelected: true,
      });
      wbMsg(`+ OSC ${osc.name}`);
    };
    $('#seqOscAdd').addEventListener('click', async () => {
      const doc = wbp().doc;
      if (!doc) return;
      try {
        const osc = await buildOscillation(doc.path || '');
        if (!osc) return;
        osc.name = uniqueOscName(doc, rackOscBaseName());
        addOscAndCue(osc);
      } catch (err) {
        wbShowError(errText(err));
      }
    });
    $('#seqOscImport').addEventListener('click', async () => {
      const doc = wbp().doc;
      if (!doc) return;
      try {
        const path = await invoke('pick_file', { kind: 'osc' });
        if (!path) return;
        const res = await invoke('osc_open', { path });
        const osc = res && res.oscillation;
        if (!osc) return;
        osc.name = uniqueOscName(doc, oscStem(path));
        addOscAndCue(osc);
      } catch (err) {
        wbShowError(errText(err));
      }
    });
    $('#seqCueDel').addEventListener('click', () => {
      const doc = wbp().doc;
      if (!doc || doc.cues.length <= 1) return;
      const index = wbp().cue;
      queueSeqEdit('structure:del', () => [{ op: 'cueRemove', index }], {
        select: (next) => Math.max(0, Math.min(next.cues.length - 1, index)),
        seekToSelected: true,
      });
    });
    const moveCue = (dir) => {
      const doc = wbp().doc;
      if (!doc) return;
      const from = wbp().cue;
      const to = from + dir;
      if (to < 0 || to >= doc.cues.length) return;
      queueSeqEdit('structure:move', () => [{ op: 'cueMove', from, to }], {
        select: () => to,
        seekToSelected: true,
      });
    };
    $('#seqCueMovePrev').addEventListener('click', () => moveCue(-1));
    $('#seqCueMoveNext').addEventListener('click', () => moveCue(1));

    // Rail: click a module to select + seek.
    $('#seqRail').addEventListener('click', (e) => {
      if (liveActive()) return; // the live run owns the transport (B25)
      const mod = e.target && e.target.closest ? e.target.closest('.sd-mod') : null;
      if (!mod) return;
      selectCue(Number(mod.dataset.index));
    });
    // Rail paging: nine modules per page.
    const pageBy = (dir) => {
      const doc = wbp().doc;
      if (!doc) return;
      const pages = Math.max(1, Math.ceil(doc.cues.length / SEQ_CUE_PAGE));
      const next = Math.max(0, Math.min(pages - 1, (Number(wbp().page) || 0) + dir));
      if (next === wbp().page) return;
      wbp().page = next;
      updateSeqRail(doc);
      updateSeqFoot(doc);
    };
    $('#seqPagePrev').addEventListener('click', () => pageBy(-1));
    $('#seqPageNext').addEventListener('click', () => pageBy(1));

    $('#wbBeat').addEventListener('input', (e) => {
      if (wbp().playing) wbStop(false);
      if (liveActive()) wbLiveStop(false, true);
      const total = wbp().doc ? Number(wbp().doc.totalBeats) || 0 : 0;
      wbp().beat = Math.max(0, Math.min(total, Number(e.target.value) || 0));
      setProjectBeatUi();
      renderProjectFrame(true);
    });

    // Live config controls re-read into the deck sub-line (clock / quantise / OSC).
    for (const sel of ['#wbClock', '#wbQuantise', '#wbOscPort', '#wbDry', '#wbMidiPort', '#wbDevice']) {
      const el = $(sel);
      if (!el) continue;
      const evt = el.type === 'checkbox' || el.tagName === 'SELECT' ? 'change' : 'input';
      el.addEventListener(evt, () => {
        updateSeqLiveSub();
        updateSeqTransportWidgets();
      });
    }
  }

  // ───────────────────────────── init ─────────────────────────────
  function init() {
    buildRackShell();
    buildSeqShell();
    ensureMidiSettingsUi();
    ensureCcBindingsDrawer();
    syncCcMarks();
    wireControls();
    wireWorkbench();
    wireRender();
    wireMotionSheet();
    updateTransport();
    updateRackEmptyState();
    setRunState('busy', 'BOOTING');
    boot();
  }

  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', init);
  else init();
})();
