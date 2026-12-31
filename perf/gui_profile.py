#!/usr/bin/env python3
"""GUI profiling pass over WebView2/WebKit CDP (default port 9222).

Drives the owb-gui window through the workbench interactions and records:
  * the backend engine metrics shown in the Analyze panel per step,
  * a V8 sampling CPU profile (100 us) of a 4 s live playback,
  * a CDP trace of a paused render + decode window,
  * Chromium Performance.getMetrics deltas (task / script / layout time, JS heap),
  * the performance-budget rows: frame cadence and per-frame split from the
    OWB_GUI_PROFILE_LOG JSONL, steady-state layout/style-recalc rates and
    paused screen-/signal-class edit latency,
  * optionally a MIDI CC latency probe (--cc-probe) and a self-test (--self-test).

Run:  python perf/gui_profile.py [--log PATH] [outdir]
      (needs owb-gui running with
       WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9222)
      python perf/gui_profile.py --self-test        (stdlib only, no browser)
      python perf/gui_profile.py --help
"""
import argparse
import asyncio
import gzip
import json
import math
import os
import sys
import time
import urllib.request

DEFAULT_OUTDIR = "perf/results/gui"
DEFAULT_PORT = 9222
DEFAULT_TARGET_FPS = 60.0

# ---------------------------------------------------------------------------
# DOM ids the interactive pass drives.
#
# The steps drive the TEK-2400 plate surfaces (Rack, SEQ, Stage) and the
# Render/Settings sheets; a renamed control only has to be updated in DOM_IDS
# and INTERACTIVE_STEPS.  --step-ids prints both tables.
# ---------------------------------------------------------------------------
DOM_IDS = {
    "play": "#btnPlay",
    "status": "#rackStatus .pl-status-text",
    "frame": "#frameReadout",
    "total": "#mTotalMs",
    "eval": "#mEvalMs",
    "crt": "#mCrtMs",
    "advance": "#mAdvanceMs",
    "transport": "#mTransportMs",
    "handle": "#mHandleMs",
    "apply": "#mApplyMs",
    "decode": "#mDecodeMs",
    "live_fps": "#mLiveFps",
    "budget": "#mBudgetPct",
    "samples": "#mSamples",
    "seam": "#mSeam",
    "osd_res": "#rackFactRaster",
    "osd_frame": "#frameReadout",
    "error": "#errorMsg",
    "error_banner": "#errorBanner",
    "exposure": '#rackLookGrid [data-param="look.exposure"] .pl-knob',
    "rotate": '#rackShapeGrid [data-param="xform.rz"] .pl-knob',
    "settings": "#settingsDialog",
}

# The interactive pass runs on the Rack plate. Knobs are plate knobs (slider
# divs): double-click opens the LCD editor, Enter commits; switches take
# ArrowUp/Home/End; Settings opens with `S` and Save/close use the sheet buttons.
OPEN_SETTINGS_JS = ("window.dispatchEvent(new KeyboardEvent('keydown', "
                    "{key:'s', code:'KeyS', bubbles:true}));")

# Interactive step table: tag, what the step does, the DOM ids it drives, the
# expression to evaluate and the settle time.  Kept separate so a UI rename is a
# table edit (see --step-ids for the flat id list).
INTERACTIVE_STEPS = [
    {
        "tag": "03_text_edit",
        "what": "edit the source glyph in the control LCD: type ABCD, Enter",
        "ids": ["#rackGlyphSlot", "#rackLcd .pl-lcd-in"],
        "expr": "(() => { document.querySelector('#rackGlyphSlot').click(); const e = document.querySelector('#rackLcd .pl-lcd-in'); e.value='ABCD'; e.dispatchEvent(new KeyboardEvent('keydown', {key:'Enter', bubbles:true})); })()",
        "settle": 1.3,
    },
    {
        "tag": "04_margin_slider",
        "what": "edit fit margin to 0.2 through the knob's LCD entry",
        "ids": ['#rackShapeGrid [data-param="fit.margin"] .pl-knob', "#rackLcd .pl-lcd-in"],
        "expr": "(() => { const k = document.querySelector('#rackShapeGrid [data-param=\"fit.margin\"] .pl-knob'); k.dispatchEvent(new MouseEvent('dblclick', {bubbles:true})); const e = document.querySelector('#rackLcd .pl-lcd-in'); e.value='0.2'; e.dispatchEvent(new KeyboardEvent('keydown', {key:'Enter', bubbles:true})); })()",
        "settle": 1.3,
    },
    {
        "tag": "05_rotate_slider",
        "what": "edit rotate to 45 degrees through the knob's LCD entry",
        "ids": ['#rackShapeGrid [data-param="xform.rz"] .pl-knob', "#rackLcd .pl-lcd-in"],
        "expr": "(() => { const k = document.querySelector('#rackShapeGrid [data-param=\"xform.rz\"] .pl-knob'); k.dispatchEvent(new MouseEvent('dblclick', {bubbles:true})); const e = document.querySelector('#rackLcd .pl-lcd-in'); e.value='45'; e.dispatchEvent(new KeyboardEvent('keydown', {key:'Enter', bubbles:true})); })()",
        "settle": 1.3,
    },
    {
        "tag": "06_warp_bend",
        "what": "open the 3D disclosure and select warp kind 0 (bend)",
        "ids": ["#rack3d", '#rack3d [data-param="warp.kind"] .pl-knob'],
        "expr": "(() => { document.querySelector('#rack3d').open = true; const e = document.querySelector('#rack3d [data-param=\"warp.kind\"] .pl-knob'); e.dispatchEvent(new KeyboardEvent('keydown', {key:'Home', bubbles:true})); })()",
        "settle": 1.3,
    },
    {
        "tag": "07_motion_spin",
        "what": "select motion preset 2 (Spin) on the preset switch",
        "ids": ["#rackMotionPreset .pl-knob"],
        "expr": "(() => { const k = document.querySelector('#rackMotionPreset .pl-knob'); k.dispatchEvent(new KeyboardEvent('keydown', {key:'Home', bubbles:true})); k.dispatchEvent(new KeyboardEvent('keydown', {key:'ArrowUp', bubbles:true})); k.dispatchEvent(new KeyboardEvent('keydown', {key:'ArrowUp', bubbles:true})); })()",
        "settle": 1.3,
    },
    {
        "tag": "08_look_oracle",
        "what": "open Settings (S), switch the look tab to Oracle, close Settings",
        "ids": ["#settingsDialog", "#lookTabs button", "#settingsCloseX"],
        "expr": "(async () => { " + OPEN_SETTINGS_JS + " await new Promise(r => setTimeout(r, 180)); document.querySelectorAll('#lookTabs button')[1].click(); await new Promise(r => setTimeout(r, 180)); document.querySelector('#settingsCloseX').click(); })()",
        "settle": 1.3,
    },
    {
        "tag": "09_profile_tek",
        "what": "open Settings (S), select the tek-2205-like profile, close Settings",
        "ids": ["#settingsDialog", "#selProfile", "#settingsCloseX"],
        "expr": "(async () => { " + OPEN_SETTINGS_JS + " await new Promise(r => setTimeout(r, 180)); const e = document.querySelector('#selProfile'); e.value='tek-2205-like'; e.dispatchEvent(new Event('change', {bubbles:true})); await new Promise(r => setTimeout(r, 180)); document.querySelector('#settingsCloseX').click(); })()",
        "settle": 1.3,
    },
    {
        "tag": "10_raster_256",
        "what": "open Settings (S), set preview raster 256, save, close Settings",
        "ids": ["#settingsDialog", "#settingsPreviewRes", "#settingsSave", "#settingsCloseX"],
        "expr": "(async () => { " + OPEN_SETTINGS_JS + " await new Promise(r => setTimeout(r, 180)); const e = document.querySelector('#settingsPreviewRes'); e.value='256'; document.querySelector('#settingsSave').click(); await new Promise(r => setTimeout(r, 420)); document.querySelector('#settingsCloseX').click(); })()",
        "settle": 1.6,
    },
    {
        "tag": "11_raster_768",
        "what": "open Settings (S), set preview raster 768, save, close Settings",
        "ids": ["#settingsDialog", "#settingsPreviewRes", "#settingsSave", "#settingsCloseX"],
        "expr": "(async () => { " + OPEN_SETTINGS_JS + " await new Promise(r => setTimeout(r, 180)); const e = document.querySelector('#settingsPreviewRes'); e.value='768'; document.querySelector('#settingsSave').click(); await new Promise(r => setTimeout(r, 420)); document.querySelector('#settingsCloseX').click(); })()",
        "settle": 2.6,
    },
    {
        "tag": "12_mixer_mute",
        "what": "toggle the G MIXER monitor mute key twice and read the audio line back",
        "ids": ["#rackMuteKey", "#rackAudioLine"],
        "expr": "(() => { const k = document.querySelector('#rackMuteKey'); k.click(); setTimeout(() => k.click(), 260); })()",
        "settle": 0.9,
    },
    {
        "tag": "13_render_open_close",
        "what": "open the Render sheet with R and close it with its close key",
        "ids": ["#renderDialog", "#renderRes", "#renderFps", "#renderCloseX"],
        "expr": "(() => { window.dispatchEvent(new KeyboardEvent('keydown', {key:'r', code:'KeyR', bubbles:true})); setTimeout(() => document.querySelector('#renderCloseX').click(), 260); })()",
        "settle": 0.9,
    },
    {
        "tag": "14_drawer_cc_list",
        "what": "open the developer drawer with D, open the CC BINDINGS section, close with its × key",
        "ids": ["#devDrawer", "#devSecCc", "#devClose"],
        "expr": "(() => { window.dispatchEvent(new KeyboardEvent('keydown', {key:'d', code:'KeyD', bubbles:true})); const s = document.querySelector('#devSecCc'); if (s) s.open = true; setTimeout(() => document.querySelector('#devClose').click(), 280); })()",
        "settle": 0.9,
    },
    {
        "tag": "15_seq_surface_switch",
        "what": "switch to the SEQ surface with 2 and back to Rack with 1",
        "ids": ["#seqSurface", "#seqRocker", "#seqStatus"],
        "expr": "(() => { window.dispatchEvent(new KeyboardEvent('keydown', {key:'2', code:'Digit2', bubbles:true})); setTimeout(() => window.dispatchEvent(new KeyboardEvent('keydown', {key:'1', code:'Digit1', bubbles:true})), 320); })()",
        "settle": 1.0,
    },
    {
        "tag": "16_stage_enter_exit",
        "what": "enter Stage with F from the Rack and leave it with Esc",
        "ids": ["#stageView", "#stageHud", "#stageCanvas"],
        "expr": "(() => { window.dispatchEvent(new KeyboardEvent('keydown', {key:'f', code:'KeyF', bubbles:true})); setTimeout(() => window.dispatchEvent(new KeyboardEvent('keydown', {key:'Escape', code:'Escape', bubbles:true})), 380); })()",
        "settle": 1.1,
    },
    {
        "tag": "17_cc_learn_cancel",
        "what": "right-click a Rack signal knob to arm MIDI CC learn and cancel with Esc",
        "ids": ['#rackShapeGrid [data-param="xform.rz"] .pl-knob', "#rackStatus .pl-status-text"],
        "expr": "(() => { const k = document.querySelector('#rackShapeGrid [data-param=\\\"xform.rz\\\"] .pl-knob'); k.dispatchEvent(new MouseEvent('contextmenu', {bubbles:true, cancelable:true})); setTimeout(() => window.dispatchEvent(new KeyboardEvent('keydown', {key:'Escape', code:'Escape', bubbles:true})), 260); })()",
        "settle": 0.9,
    },
]

RESTORE_RASTER_EXPR = (
    "(async () => { " + OPEN_SETTINGS_JS + " await new Promise(r => setTimeout(r, 180)); "
    "const e = document.querySelector('#settingsPreviewRes'); e.value='512'; "
    "document.querySelector('#settingsSave').click(); await new Promise(r => setTimeout(r, 420)); "
    "document.querySelector('#settingsCloseX').click(); })()"
)

# Paused-edit probe: parameter id, the control ids/selectors to drive (plate
# knob first, then the older registry-row selectors) and the readouts whose text
# changes when the next frame is applied.  Plate knobs are driven with a pointer
# drag; the probe falls back to a direct set_param invoke when no control exists.
PAUSED_EDIT_SELECTORS = {
    "look.exposure": {
        "control": ['#rackLookGrid [data-param="look.exposure"] .pl-knob',
                    '[data-param-id="look.exposure"]', '[data-param="look.exposure"]', "#param-look-exposure"],
        "readout": ["#mTotalMs", "#mCrtMs", "#mAdvanceMs", "#mApplyMs", "#mTransportMs", "#mHandleMs"],
        "value": 5.2,
    },
    "xform.rz": {
        "control": ['#rackShapeGrid [data-param="xform.rz"] .pl-knob',
                    '[data-param-id="xform.rz"]', '[data-param="xform.rz"]', "#param-xform-rz"],
        "readout": ["#mTotalMs", "#mCrtMs", "#mAdvanceMs", "#mApplyMs", "#mTransportMs", "#mHandleMs"],
        "value": 32.0,
    },
}


def qjs(sel):
    """A document.querySelector(...) expression for a selector."""
    return f"document.querySelector({json.dumps(sel)})"


def dom_state_expr():
    """Read the DOM state the legacy steps recorded (same keys as before)."""
    keys = ["status", "frame", "total", "eval", "crt", "advance", "transport", "handle",
            "apply", "decode", "live_fps", "budget", "samples", "seam", "osd_res",
            "osd_frame", "error"]
    sel = {k: DOM_IDS[k] for k in keys}
    sel["error_banner"] = DOM_IDS["error_banner"]
    return """(() => {
  const S = %s;
  const el = (k) => document.querySelector(S[k]);
  const txt = (k) => { const e = el(k); return e ? e.textContent : ''; };
  const banner = el('error_banner');
  return JSON.stringify({
    status: txt('status'),
    frame: txt('frame'),
    total: txt('total'),
    eval: txt('eval'),
    crt: txt('crt'),
    advance: txt('advance'),
    transport: txt('transport'),
    handle: txt('handle'),
    apply: txt('apply'),
    decode: txt('decode'),
    live: txt('live_fps'),
    budget: txt('budget'),
    samples: txt('samples'),
    seam: txt('seam'),
    osd: txt('osd_res') + '|' + txt('osd_frame'),
    err: txt('error'),
    errShown: banner ? getComputedStyle(banner).display !== 'none' : false,
    heap: (performance.memory ? performance.memory.usedJSHeapSize : 0)
  });
})()""" % json.dumps(sel)


# ---------------------------------------------------------------------------
# Statistics helpers (stdlib only)
# ---------------------------------------------------------------------------
def percentile(vals, p):
    """Linear-interpolated percentile (numpy's default method)."""
    xs = sorted(float(v) for v in vals)
    if not xs:
        return None
    if len(xs) == 1:
        return xs[0]
    k = (len(xs) - 1) * (p / 100.0)
    lo = math.floor(k)
    hi = math.ceil(k)
    if lo == hi:
        return xs[lo]
    return xs[lo] + (xs[hi] - xs[lo]) * (k - lo)


def series_stats(vals):
    """mean / median (p50) / p95 (plus min, max, count) of a numeric series."""
    xs = []
    for v in vals:
        if isinstance(v, bool) or not isinstance(v, (int, float)):
            continue
        f = float(v)
        if math.isfinite(f):
            xs.append(f)
    if not xs:
        return None
    p50 = percentile(xs, 50)
    return {
        "n": len(xs),
        "mean": round(sum(xs) / len(xs), 4),
        "median": round(p50, 4),
        "p50": round(p50, 4),
        "p95": round(percentile(xs, 95), 4),
        "min": round(min(xs), 4),
        "max": round(max(xs), 4),
    }


def _num(v):
    if isinstance(v, bool):
        return None
    if isinstance(v, (int, float)):
        f = float(v)
        return f if math.isfinite(f) else None
    if isinstance(v, str):
        try:
            f = float(v)
        except ValueError:
            return None
        return f if math.isfinite(f) else None
    return None


def _first_num(*vals):
    for v in vals:
        x = _num(v)
        if x is not None:
            return x
    return None


def parse_timestamp(v):
    """Return milliseconds, or None.

    Epoch seconds (1e8..1e11) are scaled to milliseconds; epoch milliseconds and
    relative millisecond timestamps are used as-is.  ISO-8601 strings are accepted.
    """
    x = _num(v)
    if x is not None:
        if 1e8 <= x < 1e11:
            return x * 1000.0
        return x
    if isinstance(v, str) and v.strip():
        try:
            from datetime import datetime, timezone
            dt = datetime.fromisoformat(v.strip().replace("Z", "+00:00"))
            if dt.tzinfo is None:
                dt = dt.replace(tzinfo=timezone.utc)
            return dt.timestamp() * 1000.0
        except Exception:
            return None
    return None


def normalize_record(obj):
    """Flatten one JSONL line into the fields the summary functions use.

    Two telemetry line shapes are accepted:
      * the flat per-frame line written by the front end (ts, frame, playing,
        res, simRes, mime, backendMs, evalMs, crtMs, encodeMs, advanceMs,
        imageBytes, applyMs, decodeMs, drawMs, liveFps, debugBytes);
      * the preview-transport line, which carries `transportMs` (send→receive from
        the header's `sentAtMs` stamp, issue #50) and `handleMs` (JS work in the
        channel callback) and may carry the frame header as a nested `header` object
        (header.fps, header.frame, header.imageBytes, header.previewRes, header.simRes).
    Older lines reported `ipcMs` (JS handling, mislabelled as IPC) and `sendMs`
    (the same callback handling); both are still parsed as the legacy shape.

    Common aliases (t/time/timestamp, frameIndex, totalMs, frameBytes, fps) are
    accepted as well, so an added field does not need a parser change.
    """
    if not isinstance(obj, dict):
        return None
    header = obj.get("header") if isinstance(obj.get("header"), dict) else {}
    ts = parse_timestamp(obj.get("ts", obj.get("t", obj.get("time", obj.get("timestamp")))))
    frame = _first_num(obj.get("frame"), obj.get("frameIndex"), header.get("frame"))
    playing = None
    raw_play = obj.get("playing")
    if isinstance(raw_play, bool):
        playing = raw_play
    elif isinstance(raw_play, (int, float)):
        playing = bool(raw_play)
    elif isinstance(raw_play, str):
        low = raw_play.strip().lower()
        if low in ("true", "1", "yes"):
            playing = True
        elif low in ("false", "0", "no"):
            playing = False

    backend = _first_num(obj.get("backendMs"), obj.get("totalMs"), header.get("backendMs"))
    ipc_raw = _num(obj.get("ipcMs"))
    handle = _first_num(obj.get("handleMs"), ipc_raw)
    transport = _num(obj.get("transportMs"))
    send = _num(obj.get("sendMs"))
    draw = _first_num(obj.get("drawMs"), header.get("drawMs"))
    image_bytes = _first_num(obj.get("imageBytes"), header.get("imageBytes"), obj.get("frameBytes"))
    reported_fps = _first_num(header.get("fps"), obj.get("fps"), obj.get("liveFps"))
    fps_source = None
    if _num(header.get("fps")) is not None:
        fps_source = "header.fps"
    elif _num(obj.get("fps")) is not None:
        fps_source = "fps"
    elif _num(obj.get("liveFps")) is not None:
        fps_source = "liveFps"
    res = _first_num(obj.get("res"), header.get("previewRes"))
    sim_res = _first_num(obj.get("simRes"), header.get("simRes"))
    mime = obj.get("mime") if isinstance(obj.get("mime"), str) else None

    return {
        "ts_ms": ts,
        "frame": int(frame) if frame is not None else None,
        "playing": playing,
        "res": int(res) if res is not None else None,
        "sim_res": int(sim_res) if sim_res is not None else None,
        "mime": mime,
        "backend_ms": backend,
        "ipc_ms": ipc_raw,
        "handle_ms": handle,
        "send_ms": send,
        # The preview-transport line reports the real send→receive `transportMs`; the
        # legacy preview line reported `sendMs` and the flat line `ipcMs`, both of which
        # were JS handling in the channel callback, not transport (#50).
        "transport_ms": transport if transport is not None else (
            send if send is not None else handle),
        "draw_ms": draw,
        "image_bytes": image_bytes,
        "reported_fps": reported_fps,
        "reported_fps_source": fps_source,
        "has_header": bool(header),
        "has_ipc": ipc_raw is not None,
        "has_handle": _num(obj.get("handleMs")) is not None,
        "has_send": send is not None,
        "has_transport": transport is not None,
    }


def parse_profile_lines(text):
    """Parse JSONL text into normalised records; returns (records, bad_lines)."""
    records = []
    bad = 0
    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            bad += 1
            continue
        if isinstance(obj, list):
            for item in obj:
                rec = normalize_record(item)
                if rec is None:
                    bad += 1
                else:
                    records.append(rec)
            continue
        rec = normalize_record(obj)
        if rec is None:
            bad += 1
        else:
            records.append(rec)
    return records, bad


def playback_runs(records):
    """Split records into contiguous playback runs (playing == True).

    A run ends on a playing == False line.  When the log never carries a
    `playing` field, every timestamped line is treated as playback.
    """
    has_flag = any(r["playing"] is not None for r in records)
    if not has_flag:
        return [records] if records else []
    runs = []
    cur = []
    for r in records:
        if r["playing"] is True:
            cur.append(r)
        elif r["playing"] is False:
            if cur:
                runs.append(cur)
                cur = []
        # playing is None: ignore the line without breaking a run
    if cur:
        runs.append(cur)
    return runs


def _in_window(records, window):
    """Restrict to a millisecond timestamp window when that leaves playback lines."""
    if not window:
        return records
    t0, t1 = window
    flagged = any(r["playing"] is not None for r in records)
    in_win = [r for r in records if r["ts_ms"] is not None and t0 <= r["ts_ms"] <= t1]
    if flagged:
        ok = sum(1 for r in in_win if r["playing"] is True) >= 2
    else:
        ok = len(in_win) >= 2
    return in_win if ok else records


def _playback_records(records):
    return [r for run in playback_runs(records) for r in run]


def frame_cadence(records, window=None):
    """Frame-period p50/p95 and achieved fps over the playback window."""
    records = _in_window(records, window)
    runs = playback_runs(records)
    periods = []
    frames = 0
    for run in runs:
        ts = [r["ts_ms"] for r in run if r["ts_ms"] is not None]
        frames += len(ts)
        periods.extend(b - a for a, b in zip(ts, ts[1:]) if b > a)
    reported = [
        r["reported_fps"] for r in records
        if r["playing"] is not False and r["reported_fps"] is not None and r["reported_fps"] > 0
    ]
    sources = [
        r["reported_fps_source"] for r in records
        if r["playing"] is not False and r["reported_fps"] is not None and r["reported_fps"] > 0
    ]
    out = {
        "runs": len(runs),
        "frames": frames,
        "periods": len(periods),
        "period_ms": series_stats(periods),
        "fps": None,
        "fps_source": None,
        "reported_fps": series_stats(reported),
        "reported_fps_source": sources[0] if sources else None,
    }
    if periods:
        mean_period = sum(periods) / len(periods)
        out["fps"] = round(1000.0 / mean_period, 3) if mean_period > 0 else None
        out["fps_source"] = "timestamps"
        out["span_s"] = round(sum(periods) / 1000.0, 4)
    elif reported:
        out["fps"] = round(sum(reported) / len(reported), 3)
        out["fps_source"] = "reported"
    return out


def frame_budget(records, window=None):
    """Per-frame budget split over the playback window (mean/median/p95)."""
    recs = _playback_records(_in_window(records, window))
    return {
        "frames": len(recs),
        "backendMs": series_stats([r["backend_ms"] for r in recs]),
        "transportMs": series_stats([r["transport_ms"] for r in recs]),
        "handleMs": series_stats([r["handle_ms"] for r in recs]),
        "ipcMs": series_stats([r["ipc_ms"] for r in recs]),
        "sendMs": series_stats([r["send_ms"] for r in recs]),
        "drawMs": series_stats([r["draw_ms"] for r in recs]),
        "imageBytes": series_stats([r["image_bytes"] for r in recs]),
    }


def analyze_log_text(text, window=None):
    """Summarise one OWB_GUI_PROFILE_LOG JSONL text into the budget rows."""
    records, bad = parse_profile_lines(text)
    fields = []
    if any(r["has_ipc"] for r in records):
        fields.append("ipcMs")
    if any(r["has_send"] for r in records):
        fields.append("sendMs")
    if any(r["has_header"] for r in records):
        fields.append("header")
    if any(r["has_transport"] for r in records):
        fields.append("transportMs")
    if any(r["has_handle"] for r in records):
        fields.append("handleMs")
    return {
        "lines_parsed": len(records),
        "lines_bad": bad,
        "detected_fields": fields,
        "frame_cadence": frame_cadence(records, window),
        "frame_budget": frame_budget(records, window),
    }


def steady_state_metrics(before, after, window_s=None):
    """Turn two Performance.getMetrics snapshots into the per-second UI-cost row."""
    if not isinstance(before, dict) or not isinstance(after, dict):
        return None

    def delta(key):
        if key not in before or key not in after:
            return 0.0
        a, b = _num(after.get(key)), _num(before.get(key))
        if a is None or b is None:
            return 0.0
        return a - b

    if window_s is None:
        ts_b, ts_a = _num(before.get("Timestamp")), _num(after.get("Timestamp"))
        if ts_b is not None and ts_a is not None and ts_a > ts_b:
            window_s = ts_a - ts_b
    if not window_s or window_s <= 0:
        return None

    layouts = delta("LayoutCount")
    recalcs = delta("RecalcStyleCount")
    layout_dur = delta("LayoutDuration")
    recalc_dur = delta("RecalcStyleDuration")
    script_dur = delta("ScriptDuration")
    task_dur = delta("TaskDuration")
    heap = _num(after.get("JSHeapUsedSize"))
    heap_before = _num(before.get("JSHeapUsedSize"))
    nodes = _num(after.get("Nodes"))
    nodes_before = _num(before.get("Nodes"))

    layouts_per_s = layouts / window_s
    recalcs_per_s = recalcs / window_s
    task_pct = (task_dur / window_s) * 100.0
    return {
        "window_s": round(window_s, 4),
        "layouts": round(layouts, 4),
        "layouts_per_s": round(layouts_per_s, 3),
        "recalcs": round(recalcs, 4),
        "recalcs_per_s": round(recalcs_per_s, 3),
        "layout_ms": round(layout_dur * 1000.0, 3),
        "recalc_style_ms": round(recalc_dur * 1000.0, 3),
        "script_ms": round(script_dur * 1000.0, 3),
        "task_ms": round(task_dur * 1000.0, 3),
        "task_pct": round(task_pct, 2),
        "js_heap_bytes": int(heap) if heap is not None else None,
        "js_heap_kb": round(heap / 1024.0, 1) if heap is not None else None,
        "js_heap_delta_bytes": int(heap - heap_before) if heap is not None and heap_before is not None else None,
        "nodes": int(nodes) if nodes is not None else None,
        "nodes_delta": int(nodes - nodes_before) if nodes is not None and nodes_before is not None else None,
        "budget": {
            "layouts_per_s": 0.0,
            "recalcs_per_s": 0.0,
            "task_pct": 10.0,
            "layouts_ok": abs(layouts_per_s) < 1e-9,
            "recalcs_ok": abs(recalcs_per_s) < 1e-9,
            "task_ok": abs(task_pct) <= 10.0 + 1e-9,
        },
    }


def budget_checks(rows, target_fps=DEFAULT_TARGET_FPS):
    """Compare the measured rows with the GUI performance budgets."""
    checks = []

    def add(name, budget, measured, ok):
        checks.append({"name": name, "budget": budget, "measured": measured, "ok": bool(ok)})

    cad = rows.get("frame_cadence") or {}
    bud = rows.get("frame_budget") or {}
    ss = rows.get("steady_state") or {}
    pe = rows.get("paused_edit") or {}
    target_period = 1000.0 / target_fps if target_fps else None
    fps = cad.get("fps")
    if fps is not None:
        add("live preview fps", "%g fps target" % target_fps, round(fps, 2), fps >= target_fps * 0.995)
    pm = cad.get("period_ms") or {}
    if target_period and pm.get("p95") is not None:
        limit = target_period * 1.25
        add("frame period p95", "<= %.1f ms (1.25x target)" % limit, pm["p95"], pm["p95"] <= limit * 1.005)
    if bud.get("backendMs"):
        add("backend mean", "<= 9 ms", bud["backendMs"]["mean"], bud["backendMs"]["mean"] <= 9.0)
    if bud.get("transportMs"):
        add("transport/IPC mean", "<= 5 ms at 256^2 RGBA", bud["transportMs"]["mean"],
            bud["transportMs"]["mean"] <= 5.0)
    if bud.get("drawMs"):
        add("draw mean", "<= 2 ms", bud["drawMs"]["mean"], bud["drawMs"]["mean"] <= 2.0)
    if bud.get("imageBytes"):
        add("bytes/frame median", "262144 at 256^2 RGBA", bud["imageBytes"]["median"],
            bud["imageBytes"]["median"] <= 262144)
    if ss:
        add("layouts/s", "0", ss.get("layouts_per_s"), ss.get("layouts_per_s") == 0)
        add("style recalcs/s", "0", ss.get("recalcs_per_s"), ss.get("recalcs_per_s") == 0)
        add("TaskDuration", "<= 10 % of window", ss.get("task_pct"), ss.get("task_pct", 100.0) <= 10.0)
    if pe.get("exposure_ms") is not None:
        add("paused exposure edit -> frame", "<= 20 ms", pe["exposure_ms"], pe["exposure_ms"] <= 20.0)
    if pe.get("rotate_ms") is not None:
        add("paused rotate edit -> frame", "<= 40 ms (fast seek)", pe["rotate_ms"], pe["rotate_ms"] <= 40.0)
    return checks


def _fmt_ms(v):
    if isinstance(v, (int, float)):
        return "%.1f ms" % v
    return "-"


def print_performance(rows, target_fps=DEFAULT_TARGET_FPS):
    log = rows.get("log") or {}
    if log.get("skipped") or log.get("error"):
        print("performance.log:", log.get("skip") or log.get("error"))
    else:
        print("performance.log: %s lines (%s bad) fields=%s" % (
            log.get("lines_parsed", 0), log.get("lines_bad", 0),
            ",".join(log.get("detected_fields") or []) or "-"))
    cad = rows.get("frame_cadence") or {}
    pm = cad.get("period_ms") or {}
    if pm:
        print("performance.frame_cadence: frames=%s runs=%s period p50=%s ms p95=%s ms mean=%s ms fps=%s (%s)" % (
            cad.get("frames"), cad.get("runs"), pm.get("p50"), pm.get("p95"), pm.get("mean"),
            cad.get("fps"), cad.get("fps_source")))
    bud = rows.get("frame_budget") or {}
    if bud.get("backendMs") or bud.get("transportMs"):
        parts = []
        for key in ("backendMs", "transportMs", "handleMs", "ipcMs", "sendMs", "drawMs",
                    "imageBytes"):
            s = bud.get(key)
            if s:
                parts.append("%s mean=%s median=%s p95=%s" % (key, s["mean"], s["median"], s["p95"]))
        print("performance.frame_budget: " + " | ".join(parts))
    ss = rows.get("steady_state") or {}
    if ss:
        print("performance.steady_state: window=%s s layouts=%s (%s/s) recalcs=%s (%s/s) layout=%s ms "
              "script=%s ms task=%s ms (%s %%) heap=%s KB" % (
                  ss.get("window_s"), ss.get("layouts"), ss.get("layouts_per_s"),
                  ss.get("recalcs"), ss.get("recalcs_per_s"), ss.get("layout_ms"),
                  ss.get("script_ms"), ss.get("task_ms"), ss.get("task_pct"),
                  ss.get("js_heap_kb")))
    pe = rows.get("paused_edit") or {}
    if pe:
        print("performance.paused_edit: exposure(screen)=%s rotate(signal)=%s" % (
            _fmt_ms(pe.get("exposure_ms")), _fmt_ms(pe.get("rotate_ms"))))
    for chk in rows.get("budget_checks") or []:
        print("budget: %s %s: %s (%s)" % (
            "ok" if chk["ok"] else "OVER", chk["name"], chk["measured"], chk["budget"]))


# ---------------------------------------------------------------------------
# Paused-edit probe (in-page)
# ---------------------------------------------------------------------------
def paused_edit_expr(param_id, value, control_selectors, readout_selectors, timeout_ms=3000):
    cfg = {
        "param": param_id,
        "value": value,
        "controls": control_selectors,
        "readouts": readout_selectors,
        "timeoutMs": timeout_ms,
    }
    return r"""
(async () => {
  const cfg = %s;
  const t0 = performance.now();
  const q = (sels) => { for (const s of sels) { const el = document.querySelector(s); if (el) return el; } return null; };
  const control = q(cfg.controls);
  const readouts = cfg.readouts.map((s) => document.querySelector(s)).filter(Boolean);
  const hooks = (window.__owbPerf && typeof window.__owbPerf === 'object') ? window.__owbPerf
              : (window.__owbTest && typeof window.__owbTest === 'object') ? window.__owbTest
              : (window.__owb && typeof window.__owb === 'object') ? window.__owb : null;
  const counterOf = () => {
    if (!hooks) return null;
    for (const k of ['frameCount', 'frames', 'frame', 'appliedFrames', 'lastAppliedFrame']) {
      if (typeof hooks[k] === 'number') return hooks[k];
    }
    return null;
  };
  return await new Promise((resolve) => {
    let settled = false;
    let observer = null;
    let timer = null;
    let poll = null;
    const finish = (payload) => {
      if (settled) return;
      settled = true;
      try { if (observer) observer.disconnect(); } catch (e) {}
      if (timer) clearTimeout(timer);
      if (poll) clearInterval(poll);
      document.removeEventListener('owb:frame-applied', onEvent);
      window.removeEventListener('owb-frame-applied', onEvent);
      resolve(Object.assign({ param: cfg.param, value: cfg.value, method: control ? 'dom-control' : 'set_param' }, payload));
    };
    const onEvent = (ev) => {
      let detail = null;
      try { detail = (ev && ev.detail) ? ev.detail : null; } catch (e) {}
      finish({ ok: true, ms: performance.now() - t0, method: 'frame-event', detail: detail });
    };
    document.addEventListener('owb:frame-applied', onEvent);
    window.addEventListener('owb-frame-applied', onEvent);
    timer = setTimeout(() => finish({ ok: false, ms: performance.now() - t0, error: 'timeout waiting for the next applied frame' }), cfg.timeoutMs || 3000);
    const snaps = readouts.map((el) => el.textContent);
    if (readouts.length) {
      observer = new MutationObserver(() => {
        const now = readouts.map((el) => el.textContent);
        if (now.some((v, i) => v !== snaps[i])) finish({ ok: true, ms: performance.now() - t0, method: 'dom-readout' });
      });
      readouts.forEach((el) => observer.observe(el, { childList: true, characterData: true, subtree: true }));
    }
    const c0 = counterOf();
    if (c0 != null) {
      poll = setInterval(() => {
        const c1 = counterOf();
        if (c1 != null && c1 !== c0) finish({ ok: true, ms: performance.now() - t0, method: 'frame-counter' });
      }, 1);
    }
    (async () => {
      try {
        if (control && (control.tagName === 'INPUT' || control.tagName === 'SELECT' || control.tagName === 'TEXTAREA')) {
          const evType = control.tagName === 'SELECT' ? 'change' : 'input';
          control.value = String(cfg.value);
          control.dispatchEvent(new Event(evType, { bubbles: true }));
        } else if (control && control.classList && control.classList.contains('pl-knob')) {
          const r = control.getBoundingClientRect();
          const x = r.left + r.width / 2;
          const y = r.top + r.height / 2;
          const pid = 7;
          control.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, pointerId: pid, pointerType: 'mouse', button: 0, clientX: x, clientY: y }));
          control.dispatchEvent(new PointerEvent('pointermove', { bubbles: true, pointerId: pid, pointerType: 'mouse', button: 0, clientX: x, clientY: y - 30 }));
          control.dispatchEvent(new PointerEvent('pointerup', { bubbles: true, pointerId: pid, pointerType: 'mouse', button: 0, clientX: x, clientY: y - 30 }));
        } else {
          await window.__TAURI__.core.invoke('set_param', { id: cfg.param, value: cfg.value });
        }
      } catch (err) {
        finish({ ok: false, ms: performance.now() - t0, error: String(err) });
      }
    })();
  });
})()
""" % json.dumps(cfg)


async def measure_paused_edit(c, param_id, value):
    """Time one edit end-to-end: edit dispatch until the next frame is applied."""
    sel = PAUSED_EDIT_SELECTORS[param_id]
    ctrl_sel = sel["control"][0]
    current = None
    try:
        current = await c.ev(
            "(() => { const e = document.querySelector(%s); if (!e) return null; "
            "if (e.tagName === 'INPUT' || e.tagName === 'SELECT' || e.tagName === 'TEXTAREA') return e.value; "
            "const a = e.getAttribute && e.getAttribute('aria-valuenow'); return (a !== null && a !== '') ? a : null; })()"
            % json.dumps(ctrl_sel))
    except Exception:
        current = None
    started = time.time()
    try:
        res = await c.ev(paused_edit_expr(param_id, value, sel["control"], sel["readout"]))
    except Exception as err:
        res = {"ok": False, "ms": (time.time() - started) * 1000.0, "error": str(err),
               "method": "dom-control" if current is not None else "set_param"}
    if not isinstance(res, dict):
        res = {"ok": False, "ms": None, "error": "probe returned no result"}
    if current is not None:
        try:
            await c.ev(
                "(() => { const e = document.querySelector(%s); if (!e) return; "
                "if (e.tagName === 'INPUT' || e.tagName === 'SELECT' || e.tagName === 'TEXTAREA') { "
                "  e.value = %s; e.dispatchEvent(new Event(e.tagName === 'SELECT' ? 'change' : 'input', {bubbles:true})); return; "
                "} "
                "if (e.classList && e.classList.contains('pl-knob')) { "
                "  e.dispatchEvent(new MouseEvent('dblclick', {bubbles:true})); "
                "  const inp = document.querySelector('#rackLcd .pl-lcd-in'); "
                "  if (inp) { inp.value = %s; inp.dispatchEvent(new KeyboardEvent('keydown', {key:'Enter', bubbles:true})); } "
                "} })()"
                % (json.dumps(ctrl_sel), json.dumps(str(current)), json.dumps(str(current))))
        except Exception:
            pass
    if isinstance(res.get("ms"), (int, float)):
        res["ms"] = round(res["ms"], 2)
    return res


# ---------------------------------------------------------------------------
# MIDI CC latency probe (optional mode)
# ---------------------------------------------------------------------------
CC_SAMPLES = 40          # 20 Hz for 2 s
CC_INTERVAL_MS = 50.0

CC_PROBE_MODES = {
    "echo": {
        "inject_names": ["injectCcEcho", "injectCCEcho", "injectEcho", "pushCcEcho"],
        "skip_no_hook": "no CC echo injection hook",
        "knob_selectors": ['#rackShapeGrid [data-param="xform.rz"] .pl-knob',
                           '[data-param-id="xform.rz"]', '[data-param="xform.rz"]',
                           "#param-xform-rz", '[data-cc-param="xform.rz"]'],
        "param": "xform.rz",
    },
    "midi": {
        "inject_names": ["injectCC", "injectCc", "sendCC", "sendCc", "midiCC", "sendMidiCC"],
        "skip_no_hook": "no CC injection hook",
        "knob_selectors": ['#rackShapeGrid [data-param="xform.rz"] .pl-knob',
                           '[data-param-id="xform.rz"]', '[data-param="xform.rz"]',
                           "#param-xform-rz", '[data-cc-param="xform.rz"]'],
        "param": "xform.rz",
    },
}


def cc_probe_expr(mode):
    cfg = dict(CC_PROBE_MODES[mode])
    cfg["samples"] = CC_SAMPLES
    cfg["intervalMs"] = CC_INTERVAL_MS
    cfg["values"] = [int(round(i * 127 / (CC_SAMPLES - 1))) for i in range(CC_SAMPLES)]
    cfg["lag_selectors"] = ["#ccArcLag", "[data-cc-arc-lag]", "#arcLag", "#ccLag"]
    return r"""
(async () => {
  const cfg = %s;
  const hooks = [window.__owbTest, window.owbTest, window.__owbPerf, window.__owb]
    .filter((h) => h && typeof h === 'object');
  let injector = null;
  outer: for (const h of hooks) {
    for (const name of cfg.inject_names) {
      if (typeof h[name] === 'function') { injector = { hook: h, name: name, fn: h[name] }; break outer; }
    }
  }
  if (!injector) return { skipped: true, skip: cfg.skip_no_hook };
  const q = (sels) => { for (const s of sels) { const el = document.querySelector(s); if (el) return el; } return null; };
  const knob = q(cfg.knob_selectors);
  if (!knob) return { skipped: true, skip: 'no knob element for ' + cfg.param };
  const readKnob = () => {
    if (knob.tagName === 'INPUT' || knob.tagName === 'SELECT') return Number(knob.value);
    const a = knob.getAttribute && knob.getAttribute('aria-valuenow');
    if (a != null && a !== '') return Number(a);
    const d = knob.dataset && (knob.dataset.value || knob.dataset.paramValue);
    if (d != null && d !== '') return Number(d);
    return Number(knob.textContent);
  };
  const readPageLag = () => {
    for (const h of hooks) {
      for (const k of ['arcLagMs', 'lastArcLagMs', 'ccArcLagMs']) {
        if (typeof h[k] === 'number') return h[k];
      }
    }
    for (const s of cfg.lag_selectors) {
      const el = document.querySelector(s);
      if (el) { const n = parseFloat(el.textContent); if (Number.isFinite(n)) return n; }
    }
    return null;
  };
  const counterOf = () => {
    for (const h of hooks) {
      for (const k of ['frameCount', 'frames', 'frame', 'appliedFrames', 'lastAppliedFrame']) {
        if (typeof h[k] === 'number') return h[k];
      }
    }
    return null;
  };
  let raf = 0, rafOn = true;
  const tick = () => { raf += 1; if (rafOn) requestAnimationFrame(tick); };
  requestAnimationFrame(tick);
  const useCounter = counterOf() != null;
  const samples = [];
  const tStart = performance.now();
  for (let i = 0; i < cfg.samples; i += 1) {
    const v = cfg.values[i];
    const t0 = performance.now();
    const before = readKnob();
    const raf0 = raf;
    const c0 = counterOf();
    let r;
    try { r = injector.fn.call(injector.hook, cfg.param, v); } catch (e) { r = null; }
    if (r && typeof r.then === 'function') { try { await r; } catch (e) {} }
    let changed = false, frames = null, ms = null;
    const deadline = performance.now() + 600;
    while (performance.now() < deadline) {
      await new Promise((res) => requestAnimationFrame(res));
      const now = readKnob();
      if (Number.isFinite(now) && (!Number.isFinite(before) || now !== before)) {
        changed = true;
        frames = useCounter ? (counterOf() - c0) : (raf - raf0);
        ms = performance.now() - t0;
        break;
      }
    }
    samples.push({ value: v, changed: changed, frames_behind: frames, lag_ms: ms, arc_lag_page: readPageLag() });
    const nextAt = tStart + (i + 1) * cfg.intervalMs;
    const wait = nextAt - performance.now();
    if (wait > 0) await new Promise((res) => setTimeout(res, wait));
  }
  rafOn = false;
  return { skipped: false, param: cfg.param, hook: injector.name,
           frame_counter: useCounter ? 'frame-counter' : 'raf', samples: samples };
})()
""" % json.dumps(cfg)


async def cc_ports(c):
    """MIDI input ports via the app's own command (new name first, then live_ports)."""
    for cmd in ("midi_ports", "live_ports"):
        expr = ("(async () => { try { return { ok: true, value: await window.__TAURI__.core.invoke(%s) }; } "
                "catch (e) { return { ok: false, error: String(e) }; } })()" % json.dumps(cmd))
        try:
            r = await c.ev(expr)
        except Exception:
            continue
        if isinstance(r, dict) and r.get("ok"):
            val = r.get("value")
            if isinstance(val, list):
                return val
            if isinstance(val, dict) and isinstance(val.get("ports"), list):
                return val["ports"]
    return []


def summarize_cc_probe(probe):
    samples = probe.get("samples") or []
    reflected = [s for s in samples if s.get("changed")]
    fb = [s.get("frames_behind") for s in reflected if isinstance(s.get("frames_behind"), (int, float))]
    lags = [s.get("lag_ms") for s in reflected if isinstance(s.get("lag_ms"), (int, float))]
    page_lags = [s.get("arc_lag_page") for s in samples if isinstance(s.get("arc_lag_page"), (int, float))]
    return {
        "samples_injected": len(samples),
        "samples_reflected": len(reflected),
        "frames_behind": series_stats(fb),
        "arc_lag_ms": series_stats(page_lags if page_lags else lags),
        "arc_lag_source": "page" if page_lags else ("measured" if lags else None),
        "frame_counter": probe.get("frame_counter"),
        "hook": probe.get("hook"),
        "param": probe.get("param"),
    }


async def run_cc_probe(args, outdir, mode):
    try:
        ws_url = page_ws(args.port)
    except Exception as err:
        out = {"mode": mode, "skipped": True, "skip": "no CDP page on %s" % args.port, "detail": str(err)}
        try:
            os.makedirs(outdir, exist_ok=True)
            with open(os.path.join(outdir, "cc_probe.json"), "w", encoding="utf-8") as f:
                json.dump(out, f, indent=1, ensure_ascii=False)
        except OSError:
            pass
        print("cc-probe (%s): skip: %s" % (mode, out["skip"]))
        return 0
    import websockets
    os.makedirs(outdir, exist_ok=True)
    async with websockets.connect(ws_url, max_size=256 * 1024 * 1024) as ws:
        c = Cdp(ws)
        await c.call("Runtime.enable")
        out = {"mode": mode, "skipped": False, "skip": None}
        if mode == "midi":
            ports = await cc_ports(c)
            out["ports"] = ports
            if not ports:
                out["skipped"] = True
                out["skip"] = "no MIDI input port"
            else:
                probe = await c.ev(cc_probe_expr("midi"))
                out.update(probe if isinstance(probe, dict) else {"skipped": True, "skip": "probe returned no result"})
        else:
            probe = await c.ev(cc_probe_expr("echo"))
            out.update(probe if isinstance(probe, dict) else {"skipped": True, "skip": "probe returned no result"})
        if not out.get("skipped"):
            out["summary"] = summarize_cc_probe(out)
            out["measured"] = out["summary"]["samples_reflected"] > 0
        with open(os.path.join(outdir, "cc_probe.json"), "w", encoding="utf-8") as f:
            json.dump(out, f, indent=1, ensure_ascii=False)
        if out.get("skipped"):
            print("cc-probe (%s): skip: %s" % (mode, out.get("skip")))
        else:
            s = out.get("summary") or {}
            fb = s.get("frames_behind") or {}
            lag = s.get("arc_lag_ms") or {}
            print("cc-probe (%s): samples=%s reflected=%s frames-behind median=%s p95=%s arc-lag median=%s ms p95=%s ms (%s)" % (
                mode, s.get("samples_injected"), s.get("samples_reflected"),
                fb.get("median"), fb.get("p95"), lag.get("median"), lag.get("p95"), s.get("arc_lag_source")))
        print("wrote", os.path.join(outdir, "cc_probe.json"))
    return 0


# ---------------------------------------------------------------------------
# CDP helpers
# ---------------------------------------------------------------------------
def page_ws(port=DEFAULT_PORT):
    with urllib.request.urlopen("http://127.0.0.1:%s/json/list" % port) as r:
        pages = json.load(r)
    for p in pages:
        if p.get("type") == "page":
            return p["webSocketDebuggerUrl"]
    raise SystemExit("no CDP page on %s" % port)


class Cdp:
    def __init__(self, ws):
        self.ws = ws
        self.n = 0
        self.trace_events = []
        self.collect = False

    async def call(self, method, **params):
        self.n += 1
        mid = self.n
        await self.ws.send(json.dumps({"id": mid, "method": method, "params": params}))
        while True:
            msg = json.loads(await self.ws.recv())
            if msg.get("id") == mid:
                if "error" in msg:
                    raise RuntimeError(f"{method}: {msg['error']}")
                return msg.get("result", {})
            self.on_event(msg)

    def on_event(self, msg):
        if msg.get("method") == "Tracing.dataCollected":
            if self.collect:
                self.trace_events.extend(msg["params"]["value"])

    async def ev(self, expr):
        r = await self.call("Runtime.evaluate", expression=expr, awaitPromise=True, returnByValue=True)
        if "exceptionDetails" in r:
            raise RuntimeError(json.dumps(r["exceptionDetails"])[:1000])
        return r.get("result", {}).get("value")

    async def metrics(self):
        m = await self.call("Performance.getMetrics")
        return {x["name"]: x["value"] for x in m["metrics"]}


# ---------------------------------------------------------------------------
# Full interactive profile pass
# ---------------------------------------------------------------------------
async def run_profile(args, outdir):
    import websockets
    os.makedirs(outdir, exist_ok=True)
    async with websockets.connect(page_ws(args.port), max_size=256 * 1024 * 1024) as ws:
        c = Cdp(ws)
        await c.call("Runtime.enable")
        await c.call("Performance.enable")
        await c.call("Profiler.enable")

        out = {"steps": {}}
        state_expr = dom_state_expr()

        async def state(tag):
            s = json.loads(await c.ev(state_expr))
            out["steps"][tag] = s
            print(f"-- {tag}: total={s['total']} crt={s['crt']} eval={s['eval']} adv={s['advance']} "
                  f"xfer={s['transport']} handle={s['handle']} apply={s['apply']} "
                  f"live={s['live']} osd={s['osd']}")

        await state("00_idle")

        # --- playback 4 s with a V8 CPU profile -------------------------------
        await c.call("Profiler.setSamplingInterval", interval=100)
        m_before = await c.metrics()
        await c.call("Profiler.start")
        play_js = f"{qjs(DOM_IDS['play'])}.click()"
        run_t0 = time.time() * 1000.0
        await c.ev(play_js)
        await asyncio.sleep(4.0)
        await c.ev(play_js)
        prof = await c.call("Profiler.stop")
        m_after = await c.metrics()
        run_t1 = time.time() * 1000.0
        out["play_perf_delta"] = {k: round(m_after[k] - m_before.get(k, 0), 4) for k in m_after}
        await asyncio.sleep(1.5)
        await state("01_after_play_pause")

        # JS profile: self time per function (timeDeltas mapped through samples)
        p = prof["profile"]
        nodes = {n["id"]: n for n in p["nodes"]}
        self_us = {}
        samples = p.get("samples") or []
        deltas = p.get("timeDeltas") or []
        for i, nid in enumerate(samples):
            dt = deltas[i] if i < len(deltas) else 0
            cf = nodes[nid]["callFrame"]
            key = f"{cf['functionName'] or '(anonymous)'} @ {cf['url'].split('/')[-1]}:{cf['lineNumber']}"
            self_us[key] = self_us.get(key, 0) + dt
        top = sorted(self_us.items(), key=lambda kv: -kv[1])[:40]
        out["js_profile_play"] = {
            "total_us": sum(self_us.values()),
            "samples": len(samples),
            "top": [{"fn": k, "self_ms": round(v / 1000.0, 1)} for k, v in top],
        }
        with gzip.open(f"{outdir}/js_profile_play.json.gz", "wt", encoding="utf-8") as f:
            json.dump(p, f)

        # --- pause render trace -------------------------------------------------
        c.trace_events = []
        c.collect = True
        await c.call("Tracing.start", categories="devtools.timeline,v8,blink.user_timing,disabled-by-default-devtools.timeline",
                     options="record-as-much-as-possible")
        t0 = time.time()
        await c.ev(
            f"(() => {{ const el = {qjs(DOM_IDS['exposure'])}; "
            "el.dispatchEvent(new MouseEvent('dblclick', {bubbles:true})); "
            "const inp = document.querySelector('#rackLcd .pl-lcd-in'); "
            "inp.value = '5.0'; inp.dispatchEvent(new KeyboardEvent('keydown', {key:'Enter', bubbles:true})); "
            "return inp.value; })()")
        await asyncio.sleep(1.5)
        await c.call("Tracing.end")
        # drain until complete
        for _ in range(200):
            msg = json.loads(await ws.recv())
            if msg.get("method") == "Tracing.dataCollected":
                c.trace_events.extend(msg["params"]["value"])
            if msg.get("method") == "Tracing.tracingComplete":
                break
        c.collect = False
        evs = c.trace_events
        print("trace events:", len(evs))
        by_name = {}
        for e in evs:
            if e.get("ph") == "X" and "dur" in e:
                by_name[e["name"]] = by_name.get(e["name"], 0) + e["dur"]
        top_tr = sorted(by_name.items(), key=lambda kv: -kv[1])[:25]
        out["trace_pause_exposure"] = {
            "events": len(evs),
            "top_by_total_us": [{"name": k, "total_ms": round(v / 1000.0, 2)} for k, v in top_tr],
        }
        with gzip.open(f"{outdir}/trace_pause_exposure.json.gz", "wt", encoding="utf-8") as f:
            json.dump(evs, f)
        await state("02_after_exposure")

        # --- each rack / stage interaction, sequential, settle 1.2 s -----------
        for step in INTERACTIVE_STEPS:
            await c.ev(step["expr"])
            await asyncio.sleep(step["settle"])
            await state(step["tag"])

        # back to defaults for the save test
        await c.ev(RESTORE_RASTER_EXPR)
        await asyncio.sleep(2.0)
        await state("12_back_512")

        # --- paused edit latency: one screen-class, one signal-class -----------
        paused = {}
        for key, param_id in (("exposure", "look.exposure"), ("rotate", "xform.rz")):
            res = await measure_paused_edit(c, param_id, PAUSED_EDIT_SELECTORS[param_id]["value"])
            paused[key] = res
            paused[f"{key}_ms"] = res.get("ms") if res.get("ok") else None
            await asyncio.sleep(0.8)  # let the restore render settle before the next probe

        # export PNG via the backend command, timed in the page
        out["save_png"] = await c.ev("""(async () => {
            const t0 = performance.now();
            try { await window.__TAURI__.core.invoke('save_rendered_png', { path: '%s/owb_gui_export.png' }); return {ok: true, ms: performance.now() - t0}; }
            catch (e) { return {ok: false, err: String(e)}; }
        })()""" % outdir.replace("\\", "/"))

        m_end = await c.metrics()
        out["perf_metrics_end"] = {k: round(v, 4) for k, v in m_end.items()}

        # --- performance-budget rows -------------------------------------------
        rows = {
            "frame_cadence": None,
            "frame_budget": None,
            "steady_state": steady_state_metrics(m_before, m_after),
            "paused_edit": paused,
            "log": None,
        }
        log_path = args.log or os.environ.get("OWB_GUI_PROFILE_LOG") or None
        if log_path:
            try:
                with open(log_path, "r", encoding="utf-8", errors="replace") as f:
                    text = f.read()
                log = analyze_log_text(text, window=(run_t0, run_t1))
                rows["log"] = {"path": log_path, "lines_parsed": log["lines_parsed"],
                               "lines_bad": log["lines_bad"], "detected_fields": log["detected_fields"]}
                rows["frame_cadence"] = log["frame_cadence"]
                rows["frame_budget"] = log["frame_budget"]
            except OSError as err:
                rows["log"] = {"path": log_path, "error": str(err)}
        else:
            rows["log"] = {"skipped": True, "skip": "no profile log (set OWB_GUI_PROFILE_LOG or pass --log)"}
        rows["budget_checks"] = budget_checks(rows, args.target_fps)
        out["performance"] = rows
        print_performance(rows, args.target_fps)

        with open(f"{outdir}/gui_profile.json", "w", encoding="utf-8") as f:
            f.write(json.dumps(out, indent=1, ensure_ascii=False))
        print("wrote", f"{outdir}/gui_profile.json")


# ---------------------------------------------------------------------------
# Self-test (inline synthetic JSONL + metrics; stdlib only)
# ---------------------------------------------------------------------------
SELF_TEST_LEGACY_JSONL = """\
{"ts": 1000, "frame": 0, "playing": false, "res": 512, "simRes": 512, "look": "scope", "profile": "ideal-dc", "mime": "image/png", "backendMs": 60.0, "evalMs": 0.4, "crtMs": 50.0, "encodeMs": 1.5, "advanceMs": 0.0, "imageBytes": 156985, "ipcMs": 70.0, "applyMs": 3.0, "decodeMs": 0.0, "drawMs": 3.0, "liveFps": 0, "debugBytes": 0}
{"ts": 1100, "frame": 0, "playing": true, "res": 256, "simRes": 512, "look": "scope", "profile": "ideal-dc", "mime": "image/x-rgb", "backendMs": 10.0, "evalMs": 0.04, "crtMs": 8.0, "encodeMs": 0.02, "advanceMs": 0.0, "imageBytes": 196608, "ipcMs": 20.0, "applyMs": 1.0, "decodeMs": 0.0, "drawMs": 2.0, "liveFps": 10.0, "debugBytes": 0}
{"ts": 1200, "frame": 1, "playing": true, "res": 256, "simRes": 512, "look": "scope", "profile": "ideal-dc", "mime": "image/x-rgb", "backendMs": 11.0, "evalMs": 0.04, "crtMs": 8.0, "encodeMs": 0.02, "advanceMs": 0.0, "imageBytes": 196608, "ipcMs": 22.0, "applyMs": 1.0, "decodeMs": 0.0, "drawMs": 2.5, "liveFps": 10.0, "debugBytes": 0}
{"ts": 1300, "frame": 2, "playing": true, "res": 256, "simRes": 512, "look": "scope", "profile": "ideal-dc", "mime": "image/x-rgb", "backendMs": 12.0, "evalMs": 0.04, "crtMs": 8.0, "encodeMs": 0.02, "advanceMs": 0.0, "imageBytes": 196608, "ipcMs": 24.0, "applyMs": 1.0, "decodeMs": 0.0, "drawMs": 3.0, "liveFps": 10.0, "debugBytes": 0}
{"ts": 1400, "frame": 3, "playing": true, "res": 256, "simRes": 512, "look": "scope", "profile": "ideal-dc", "mime": "image/x-rgb", "backendMs": 13.0, "evalMs": 0.04, "crtMs": 8.0, "encodeMs": 0.02, "advanceMs": 0.0, "imageBytes": 196608, "ipcMs": 26.0, "applyMs": 1.0, "decodeMs": 0.0, "drawMs": 3.5, "liveFps": 10.0, "debugBytes": 0}
{"ts": 1500, "frame": 3, "playing": false, "res": 512, "simRes": 512, "look": "scope", "profile": "ideal-dc", "mime": "image/png", "backendMs": 20.0, "evalMs": 0.04, "crtMs": 15.0, "encodeMs": 1.0, "advanceMs": 0.0, "imageBytes": 150000, "ipcMs": 25.0, "applyMs": 1.0, "decodeMs": 0.0, "drawMs": 9.0, "liveFps": 0, "debugBytes": 0}
not json
"""

SELF_TEST_EXTENDED_JSONL = """\
{"ts": 10000, "frame": 0, "playing": true, "backendMs": 8.0, "sendMs": 1.0, "drawMs": 0.5, "header": {"v": 1, "surface": "rack", "frame": 0, "beat": 0.0, "fps": 50.0, "previewRes": 256, "simRes": 512, "imageBytes": 262144, "gains": [1, 1, 0, 0], "mute": false, "cc": []}}
{"ts": 10016, "frame": 1, "playing": true, "backendMs": 8.0, "sendMs": 2.0, "drawMs": 0.5, "header": {"v": 1, "surface": "rack", "frame": 1, "beat": 0.0, "fps": 50.0, "previewRes": 256, "simRes": 512, "imageBytes": 262144, "gains": [1, 1, 0, 0], "mute": false, "cc": []}}
{"ts": 10033, "frame": 2, "playing": true, "backendMs": 8.0, "sendMs": 3.0, "drawMs": 0.5, "header": {"v": 1, "surface": "rack", "frame": 2, "beat": 0.0, "fps": 50.0, "previewRes": 256, "simRes": 512, "imageBytes": 262144, "gains": [1, 1, 0, 0], "mute": false, "cc": []}}
{"ts": 10051, "frame": 3, "playing": true, "backendMs": 8.0, "sendMs": 4.0, "drawMs": 0.5, "header": {"v": 1, "surface": "rack", "frame": 3, "beat": 0.0, "fps": 50.0, "previewRes": 256, "simRes": 512, "imageBytes": 262144, "gains": [1, 1, 0, 0], "mute": false, "cc": []}}
{"ts": 10070, "frame": 4, "playing": true, "backendMs": 8.0, "sendMs": 5.0, "drawMs": 0.5, "header": {"v": 1, "surface": "rack", "frame": 4, "beat": 0.0, "fps": 50.0, "previewRes": 256, "simRes": 512, "imageBytes": 262144, "gains": [1, 1, 0, 0], "mute": false, "cc": []}}
{"ts": 10100, "frame": 5, "playing": true, "backendMs": 8.0, "sendMs": 6.0, "drawMs": 0.5, "header": {"v": 1, "surface": "rack", "frame": 5, "beat": 0.0, "fps": 50.0, "previewRes": 256, "simRes": 512, "imageBytes": 262144, "gains": [1, 1, 0, 0], "mute": false, "cc": []}}
"""

SELF_TEST_HANDLE_JSONL = """\
{"ts": 20000, "frame": 0, "playing": true, "backendMs": 8.0, "transportMs": 0.3, "handleMs": 0.4, "drawMs": 0.5, "header": {"fps": 60.0, "frame": 0, "previewRes": 256, "simRes": 512, "imageBytes": 262144, "sentAtMs": 1.0}}
{"ts": 20016, "frame": 1, "playing": true, "backendMs": 8.0, "transportMs": 0.5, "handleMs": 0.6, "drawMs": 0.5, "header": {"fps": 60.0, "frame": 1, "previewRes": 256, "simRes": 512, "imageBytes": 262144, "sentAtMs": 2.0}}
{"ts": 20033, "frame": 2, "playing": true, "backendMs": 8.0, "transportMs": 0.4, "handleMs": 0.5, "drawMs": 0.5, "header": {"fps": 60.0, "frame": 2, "previewRes": 256, "simRes": 512, "imageBytes": 262144, "sentAtMs": 3.0}}
"""

SELF_TEST_METRICS_BEFORE = {
    "Timestamp": 100.0, "LayoutCount": 40.0, "RecalcStyleCount": 60.0,
    "LayoutDuration": 1.2, "RecalcStyleDuration": 0.2, "ScriptDuration": 0.3,
    "TaskDuration": 0.8, "JSHeapUsedSize": 1000000.0, "Nodes": 200.0,
}
SELF_TEST_METRICS_AFTER = {
    "Timestamp": 104.0, "LayoutCount": 40.0, "RecalcStyleCount": 60.0,
    "LayoutDuration": 1.2, "RecalcStyleDuration": 0.2, "ScriptDuration": 0.6,
    "TaskDuration": 1.2, "JSHeapUsedSize": 1500000.0, "Nodes": 215.0,
}
SELF_TEST_CHURN_BEFORE = {
    "Timestamp": 0.0, "LayoutCount": 100.0, "RecalcStyleCount": 200.0,
    "LayoutDuration": 0.0, "RecalcStyleDuration": 0.0, "ScriptDuration": 0.0,
    "TaskDuration": 0.0, "JSHeapUsedSize": 500.0, "Nodes": 10.0,
}
SELF_TEST_CHURN_AFTER = {
    "Timestamp": 4.0, "LayoutCount": 124.0, "RecalcStyleCount": 236.0,
    "LayoutDuration": 0.1, "RecalcStyleDuration": 0.02, "ScriptDuration": 0.02,
    "TaskDuration": 0.44, "JSHeapUsedSize": 500.0, "Nodes": 10.0,
}


def self_test():
    failures = []

    def check(name, got, want, tol=1e-6):
        if isinstance(want, (int, float)) and not isinstance(want, bool):
            ok = isinstance(got, (int, float)) and abs(got - want) <= tol
        else:
            ok = got == want
        if not ok:
            failures.append("%s: got %r, want %r" % (name, got, want))

    legacy = analyze_log_text(SELF_TEST_LEGACY_JSONL)
    lc, lb = legacy["frame_cadence"], legacy["frame_budget"]
    check("legacy.lines_parsed", legacy["lines_parsed"], 6)
    check("legacy.lines_bad", legacy["lines_bad"], 1)
    check("legacy.fields", legacy["detected_fields"], ["ipcMs"])
    check("legacy.frames", lc["frames"], 4)
    check("legacy.runs", lc["runs"], 1)
    check("legacy.period.p50", lc["period_ms"]["p50"], 100.0)
    check("legacy.period.p95", lc["period_ms"]["p95"], 100.0)
    check("legacy.period.mean", lc["period_ms"]["mean"], 100.0)
    check("legacy.fps", lc["fps"], 10.0)
    check("legacy.fps_source", lc["fps_source"], "timestamps")
    check("legacy.backend.mean", lb["backendMs"]["mean"], 11.5)
    check("legacy.backend.median", lb["backendMs"]["median"], 11.5)
    check("legacy.backend.p95", lb["backendMs"]["p95"], 12.85)
    check("legacy.transport.mean", lb["transportMs"]["mean"], 23.0)
    check("legacy.transport.median", lb["transportMs"]["median"], 23.0)
    check("legacy.transport.p95", lb["transportMs"]["p95"], 25.7)
    check("legacy.ipc.mean", lb["ipcMs"]["mean"], 23.0)
    check("legacy.send.absent", lb["sendMs"], None)
    check("legacy.draw.mean", lb["drawMs"]["mean"], 2.75)
    check("legacy.draw.p95", lb["drawMs"]["p95"], 3.425)
    check("legacy.bytes.median", lb["imageBytes"]["median"], 196608.0)
    check("legacy.reported_fps.mean", lc["reported_fps"]["mean"], 10.0)

    ext = analyze_log_text(SELF_TEST_EXTENDED_JSONL)
    ec, eb = ext["frame_cadence"], ext["frame_budget"]
    check("ext.fields", ext["detected_fields"], ["sendMs", "header"])
    check("ext.frames", ec["frames"], 6)
    check("ext.period.mean", ec["period_ms"]["mean"], 20.0)
    check("ext.period.p50", ec["period_ms"]["p50"], 18.0)
    check("ext.period.p95", ec["period_ms"]["p95"], 27.8)
    check("ext.fps", ec["fps"], 50.0)
    check("ext.reported_fps.mean", ec["reported_fps"]["mean"], 50.0)
    check("ext.reported_fps.source", ec["reported_fps_source"], "header.fps")
    check("ext.backend.mean", eb["backendMs"]["mean"], 8.0)
    check("ext.transport.mean", eb["transportMs"]["mean"], 3.5)
    check("ext.transport.median", eb["transportMs"]["median"], 3.5)
    check("ext.transport.p95", eb["transportMs"]["p95"], 5.75)
    check("ext.send.mean", eb["sendMs"]["mean"], 3.5)
    check("ext.ipc.absent", eb["ipcMs"], None)
    check("ext.draw.mean", eb["drawMs"]["mean"], 0.5)
    check("ext.bytes.median", eb["imageBytes"]["median"], 262144.0)

    handle_log = analyze_log_text(SELF_TEST_HANDLE_JSONL)
    hc, hb = handle_log["frame_cadence"], handle_log["frame_budget"]
    check("handle.fields", handle_log["detected_fields"], ["header", "transportMs", "handleMs"])
    check("handle.frames", hc["frames"], 3)
    check("handle.transport.mean", hb["transportMs"]["mean"], 0.4)
    check("handle.handle.mean", hb["handleMs"]["mean"], 0.5)
    check("handle.ipc.absent", hb["ipcMs"], None)
    check("handle.send.absent", hb["sendMs"], None)

    combined = analyze_log_text(SELF_TEST_LEGACY_JSONL + "\n" + SELF_TEST_EXTENDED_JSONL)
    cc = combined["frame_cadence"]
    check("combined.frames", cc["frames"], 10)
    check("combined.runs", cc["runs"], 2)
    check("combined.period.p50", cc["period_ms"]["p50"], 24.5)
    check("combined.period.p95", cc["period_ms"]["p95"], 100.0)
    check("combined.fps", cc["fps"], 20.0)

    windowed = analyze_log_text(SELF_TEST_LEGACY_JSONL, window=(1090.0, 1450.0))
    check("window.frames", windowed["frame_cadence"]["frames"], 4)
    check("window.fps", windowed["frame_cadence"]["fps"], 10.0)

    ss = steady_state_metrics(SELF_TEST_METRICS_BEFORE, SELF_TEST_METRICS_AFTER)
    check("steady.window", ss["window_s"], 4.0)
    check("steady.layouts_per_s", ss["layouts_per_s"], 0.0)
    check("steady.recalcs_per_s", ss["recalcs_per_s"], 0.0)
    check("steady.layout_ms", ss["layout_ms"], 0.0)
    check("steady.script_ms", ss["script_ms"], 300.0)
    check("steady.task_ms", ss["task_ms"], 400.0)
    check("steady.task_pct", ss["task_pct"], 10.0)
    check("steady.heap_bytes", ss["js_heap_bytes"], 1500000)
    check("steady.nodes_delta", ss["nodes_delta"], 15)
    check("steady.budget.layouts_ok", ss["budget"]["layouts_ok"], True)
    check("steady.budget.recalcs_ok", ss["budget"]["recalcs_ok"], True)
    check("steady.budget.task_ok", ss["budget"]["task_ok"], True)

    churn = steady_state_metrics(SELF_TEST_CHURN_BEFORE, SELF_TEST_CHURN_AFTER)
    check("churn.layouts_per_s", churn["layouts_per_s"], 6.0)
    check("churn.recalcs_per_s", churn["recalcs_per_s"], 9.0)
    check("churn.task_pct", churn["task_pct"], 11.0)
    check("churn.layout_ms", churn["layout_ms"], 100.0)
    check("churn.budget.layouts_ok", churn["budget"]["layouts_ok"], False)
    check("churn.budget.task_ok", churn["budget"]["task_ok"], False)

    check("percentile.single", percentile([5.0], 95), 5.0)
    check("percentile.two", percentile([10.0, 20.0], 50), 15.0)

    if failures:
        print("self-test: FAIL")
        for f in failures:
            print("  FAIL", f)
        return 1
    print("self-test: ok")
    print("  legacy flat: frames=%s period p50=%s p95=%s ms fps=%s | backend mean=%s p95=%s | "
          "transport mean=%s p95=%s | draw mean=%s p95=%s | bytes median=%s" % (
              lc["frames"], lc["period_ms"]["p50"], lc["period_ms"]["p95"], lc["fps"],
              lb["backendMs"]["mean"], lb["backendMs"]["p95"],
              lb["transportMs"]["mean"], lb["transportMs"]["p95"],
              lb["drawMs"]["mean"], lb["drawMs"]["p95"], lb["imageBytes"]["median"]))
    print("  extended header/sendMs: frames=%s period p50=%s p95=%s ms fps=%s | backend mean=%s p95=%s | "
          "transport mean=%s p95=%s | draw mean=%s p95=%s | bytes median=%s" % (
              ec["frames"], ec["period_ms"]["p50"], ec["period_ms"]["p95"], ec["fps"],
              eb["backendMs"]["mean"], eb["backendMs"]["p95"],
              eb["transportMs"]["mean"], eb["transportMs"]["p95"],
              eb["drawMs"]["mean"], eb["drawMs"]["p95"], eb["imageBytes"]["median"]))
    print("  combined runs: frames=%s period p50=%s p95=%s ms fps=%s" % (
        cc["frames"], cc["period_ms"]["p50"], cc["period_ms"]["p95"], cc["fps"]))
    print("  steady-state: layouts/s=%s recalcs/s=%s layout_ms=%s task_ms=%s task_pct=%s heap_kb=%s" % (
        ss["layouts_per_s"], ss["recalcs_per_s"], ss["layout_ms"], ss["task_ms"],
        ss["task_pct"], ss["js_heap_kb"]))
    print("  steady-state churn: layouts/s=%s recalcs/s=%s task_pct=%s" % (
        churn["layouts_per_s"], churn["recalcs_per_s"], churn["task_pct"]))
    return 0


def print_step_ids():
    print("interactive steps:")
    for step in INTERACTIVE_STEPS:
        print("%s: %s" % (step["tag"], step["what"]))
        print("  ids: %s" % " ".join(step["ids"]))
    print("flow controls:")
    for key in ("play", "exposure", "rotate", "settings"):
        print("  %s: %s" % (key, DOM_IDS[key]))
    print("state readouts:")
    for key in ("status", "frame", "total", "eval", "crt", "advance", "transport", "handle",
                "apply", "decode", "live_fps", "budget", "samples", "seam", "osd_res",
                "osd_frame", "error", "error_banner"):
        print("  %s: %s" % (key, DOM_IDS[key]))
    print("step expression selectors:")
    sel = []
    for step in INTERACTIVE_STEPS:
        for sid in step["ids"]:
            if sid not in sel:
                sel.append(sid)
    print("  " + " ".join(sel))


def build_parser():
    p = argparse.ArgumentParser(
        prog="gui_profile.py",
        description="Drive owb-gui over the browser devtools protocol (CDP) and record the "
                    "interactive steps, a V8 CPU profile, a trace, the Performance.getMetrics "
                    "deltas and the GUI performance-budget rows (frame cadence, per-frame "
                    "split, steady-state UI cost, paused-edit latency).",
        epilog="The interactive pass needs the app running with a remote debugging port "
               "(WebView2: WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9222). "
               "--self-test and --step-ids need only the Python standard library.",
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    p.add_argument("outdir", nargs="?", default=DEFAULT_OUTDIR,
                   help="output directory for gui_profile.json and the .json.gz artefacts "
                        "(default: %(default)s)")
    p.add_argument("--log", metavar="PATH", default=None,
                   help="OWB_GUI_PROFILE_LOG JSONL path for the frame-cadence and per-frame rows "
                        "(default: $OWB_GUI_PROFILE_LOG when set)")
    p.add_argument("--target-fps", type=float, default=DEFAULT_TARGET_FPS, metavar="FPS",
                   help="preview target fps used for the frame-period p95 budget check "
                        "(default: %(default)s)")
    p.add_argument("--cc-probe", nargs="?", const="midi", choices=["midi", "echo"], default=None,
                   metavar="MODE",
                   help="run only the MIDI CC latency probe and exit (MODE: midi (default) drives "
                        "a CC at 20 Hz into a bound parameter for 2 s; echo injects the preview "
                        "header CC echo and measures the UI-side arc lag). Skips cleanly with "
                        "'skip: no MIDI input port' when the host has none")
    p.add_argument("--self-test", action="store_true",
                   help="run the inline synthetic JSONL + metrics assertions without a browser "
                        "or the app (stdlib only) and exit")
    p.add_argument("--step-ids", action="store_true",
                   help="print the interactive step table with the DOM ids it drives and exit")
    p.add_argument("--port", type=int, default=DEFAULT_PORT,
                   help="CDP remote-debugging port (default: %(default)s)")
    return p


def main(argv=None):
    args = build_parser().parse_args(argv)
    if args.self_test:
        return self_test()
    if args.step_ids:
        print_step_ids()
        return 0
    if args.cc_probe:
        return asyncio.run(run_cc_probe(args, args.outdir, args.cc_probe))
    asyncio.run(run_profile(args, args.outdir))
    return 0


if __name__ == "__main__":
    sys.exit(main())
