/* Preview draw worker: owns the OffscreenCanvas 2D contexts of the preview
   surfaces and paints RGBA8 frames pushed by the preview transport.

   Protocol (main -> worker):
     { type: 'register', key, canvas }            once per canvas, canvas transferred
     { type: 'frame', targets, header, buffer, offset, bytes, w, h }
                                                  buffer is the transferred frame
                                                  payload: [u32 header_len][JSON][RGBA8]
     { type: 'clear', key }                       blank one surface (Stage exit)
   worker -> main:
     { type: 'drawn', frame, drawMs, targets }    one per painted frame

   Each frame is wrapped in an ImageData view over the transferred buffer (no copy,
   no pixel loop) and painted once per animation frame; a frame that arrives while
   another one is still waiting replaces it, so a slow display drops stale frames
   instead of queueing them. */

'use strict';

const canvases = new Map(); // key -> { canvas, ctx, width, height }
let pending = null; // the newest undrawn frame
let raf = 0;

function drawPending() {
  raf = 0;
  const job = pending;
  pending = null;
  if (!job) return;
  const t0 = performance.now();
  const width = job.w || 0;
  const height = job.h || width;
  for (const key of job.targets || []) {
    const slot = canvases.get(key);
    if (!slot) continue;
    if (slot.canvas.width !== width) slot.canvas.width = width;
    if (slot.canvas.height !== height) slot.canvas.height = height;
    if (!slot.ctx) slot.ctx = slot.canvas.getContext('2d');
    if (!slot.ctx) continue;
    // A view over the transferred payload after the JSON header: no copy, alpha 255.
    const view = new Uint8ClampedArray(job.buffer, job.offset, job.bytes);
    const image = new ImageData(view, width, height);
    slot.ctx.putImageData(image, 0, 0);
  }
  postMessage({
    type: 'drawn',
    frame: job.header ? job.header.frame : 0,
    drawMs: performance.now() - t0,
    targets: job.targets || [],
  });
}

function clearTarget(key) {
  const slot = canvases.get(key);
  if (!slot) return;
  if (!slot.ctx) slot.ctx = slot.canvas.getContext('2d');
  if (slot.ctx) slot.ctx.clearRect(0, 0, slot.canvas.width, slot.canvas.height);
}

self.onmessage = (event) => {
  const msg = event.data;
  if (!msg || typeof msg !== 'object') return;
  if (msg.type === 'register') {
    canvases.set(msg.key, { canvas: msg.canvas, ctx: null });
    return;
  }
  if (msg.type === 'frame') {
    // Latest wins: replace an undrawn frame with the newer one.
    pending = msg;
    if (!raf) raf = requestAnimationFrame(drawPending);
    return;
  }
  if (msg.type === 'clear') {
    if (pending && Array.isArray(pending.targets)) {
      pending.targets = pending.targets.filter((key) => key !== msg.key);
    }
    clearTarget(msg.key);
  }
};
