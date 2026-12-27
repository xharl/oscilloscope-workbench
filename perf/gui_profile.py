#!/usr/bin/env python3
"""GUI profiling pass over WebView2 CDP (port 9222).

Drives the owb-gui window through every workbench interaction and records:
  * the backend engine metrics shown in the Analyze panel per step,
  * a V8 sampling CPU profile (100 µs) of a 4 s live playback,
  * a CDP trace of a paused render + decode window,
  * Chromium Performance.getMetrics deltas (task / script / layout time, JS heap).

Run:  python perf/gui_profile.py [outdir]     (needs owb-gui running with
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9222)
"""
import asyncio
import gzip
import json
import sys
import time
import urllib.request

import websockets

OUT = sys.argv[1] if len(sys.argv) > 1 else "perf/results/gui"


def page_ws():
    with urllib.request.urlopen("http://127.0.0.1:9222/json/list") as r:
        pages = json.load(r)
    for p in pages:
        if p.get("type") == "page":
            return p["webSocketDebuggerUrl"]
    raise SystemExit("no CDP page on 9222")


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


DOM_STATE = """JSON.stringify({
  status: document.querySelector('#statusText').textContent,
  frame: document.querySelector('#frameReadout').textContent,
  total: document.querySelector('#mTotalMs').textContent,
  eval: document.querySelector('#mEvalMs').textContent,
  crt: document.querySelector('#mCrtMs').textContent,
  advance: document.querySelector('#mAdvanceMs').textContent,
  ipc: document.querySelector('#mIpcMs').textContent,
  apply: document.querySelector('#mApplyMs').textContent,
  decode: document.querySelector('#mDecodeMs').textContent,
  live: document.querySelector('#mLiveFps').textContent,
  budget: document.querySelector('#mBudgetPct').textContent,
  samples: document.querySelector('#mSamples').textContent,
  seam: document.querySelector('#mSeam').textContent,
  osd: document.querySelector('#osdRes').textContent + '|' + document.querySelector('#osdFrame').textContent,
  err: document.querySelector('#errorMsg').textContent,
  errShown: getComputedStyle(document.querySelector('#errorBanner')).display !== 'none',
  heap: (performance.memory ? performance.memory.usedJSHeapSize : 0)
})"""


async def main():
    import os
    os.makedirs(OUT, exist_ok=True)
    async with websockets.connect(page_ws(), max_size=256 * 1024 * 1024) as ws:
        c = Cdp(ws)
        await c.call("Runtime.enable")
        await c.call("Performance.enable")
        await c.call("Profiler.enable")

        out = {"steps": {}}

        async def state(tag):
            s = json.loads(await c.ev(DOM_STATE))
            out["steps"][tag] = s
            print(f"-- {tag}: total={s['total']} crt={s['crt']} eval={s['eval']} adv={s['advance']} "
                  f"ipc={s['ipc']} apply={s['apply']} live={s['live']} osd={s['osd']}")

        await state("00_idle")

        # --- playback 4 s with a V8 CPU profile -------------------------------
        await c.call("Profiler.setSamplingInterval", interval=100)
        m_before = await c.metrics()
        await c.call("Profiler.start")
        await c.ev("document.querySelector('#btnPlay').click()")
        await asyncio.sleep(4.0)
        await c.ev("document.querySelector('#btnPlay').click()")
        prof = await c.call("Profiler.stop")
        m_after = await c.metrics()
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
        with gzip.open(f"{OUT}/js_profile_play.json.gz", "wt", encoding="utf-8") as f:
            json.dump(p, f)

        # --- pause render trace -------------------------------------------------
        c.trace_events = []
        c.collect = True
        await c.call("Tracing.start", categories="devtools.timeline,v8,blink.user_timing,disabled-by-default-devtools.timeline",
                     options="record-as-much-as-possible")
        t0 = time.time()
        await c.ev("(() => { const el = document.querySelector('#pExposure'); el.value = '5.0'; el.dispatchEvent(new Event('input', {bubbles:true})); return el.value; })()")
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
        with gzip.open(f"{OUT}/trace_pause_exposure.json.gz", "wt", encoding="utf-8") as f:
            json.dump(evs, f)
        await state("02_after_exposure")

        # --- each rack / stage interaction, sequential, settle 1.2 s -----------
        steps = [
            ("03_text_edit", "(() => { const e = document.querySelector('#srcText'); e.value='ABCD'; e.dispatchEvent(new Event('input', {bubbles:true})); })()", 1.3),
            ("04_margin_slider", "(() => { const e = document.querySelector('#pMargin'); e.value='0.2'; e.dispatchEvent(new Event('input', {bubbles:true})); })()", 1.3),
            ("05_rotate_slider", "(() => { const e = document.querySelector('#pRot'); e.value='45'; e.dispatchEvent(new Event('input', {bubbles:true})); })()", 1.3),
            ("06_warp_bend", "(() => { document.querySelector('#rackAdvanced').open = true; document.querySelector('#rack3d').open = true; const e = document.querySelector('#param-warp-kind'); e.value='0'; e.dispatchEvent(new Event('change', {bubbles:true})); })()", 1.3),
            ("07_motion_spin", "(() => { const e = document.querySelector('#motionPreset'); e.value='2'; e.dispatchEvent(new Event('change', {bubbles:true})); })()", 1.3),
            ("08_look_oracle", "(() => { document.querySelector('#btnSettings').click(); document.querySelectorAll('#lookTabs button')[1].click(); document.querySelector('#settingsCloseX').click(); })()", 1.3),
            ("09_profile_tek", "(() => { document.querySelector('#btnSettings').click(); const e = document.querySelector('#selProfile'); e.value='tek-2205-like'; e.dispatchEvent(new Event('change', {bubbles:true})); document.querySelector('#settingsCloseX').click(); })()", 1.3),
            ("10_raster_256", "(() => { document.querySelector('#btnSettings').click(); const e = document.querySelector('#settingsPreviewRes'); e.value='256'; document.querySelector('#settingsSave').click(); document.querySelector('#settingsCloseX').click(); })()", 1.6),
            ("11_raster_768", "(() => { document.querySelector('#btnSettings').click(); const e = document.querySelector('#settingsPreviewRes'); e.value='768'; document.querySelector('#settingsSave').click(); document.querySelector('#settingsCloseX').click(); })()", 2.6),
        ]
        for tag, expr, settle in steps:
            await c.ev(expr)
            await asyncio.sleep(settle)
            await state(tag)

        # back to defaults for the save test
        await c.ev("(() => { document.querySelector('#btnSettings').click(); const e = document.querySelector('#settingsPreviewRes'); e.value='512'; document.querySelector('#settingsSave').click(); document.querySelector('#settingsCloseX').click(); })()")
        await asyncio.sleep(2.0)
        await state("12_back_512")

        # export PNG via the backend command, timed in the page
        out["save_png"] = await c.ev("""(async () => {
            const t0 = performance.now();
            try { await window.__TAURI__.core.invoke('save_rendered_png', { path: '%s/owb_gui_export.png' }); return {ok: true, ms: performance.now() - t0}; }
            catch (e) { return {ok: false, err: String(e)}; }
        })()""" % OUT.replace("\\", "/"))

        m_end = await c.metrics()
        out["perf_metrics_end"] = {k: round(v, 4) for k, v in m_end.items()}
        open(f"{OUT}/gui_profile.json", "w", encoding="utf-8").write(json.dumps(out, indent=1, ensure_ascii=False))
        print("wrote", f"{OUT}/gui_profile.json")


asyncio.run(main())
