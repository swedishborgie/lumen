/**
 * Unit tests for ResizeManager (web/ui/resize.mjs).
 *
 * happy-dom provides a ResizeObserver class but never fires it (no layout), so
 * the observer callback is captured by stubbing globalThis.ResizeObserver
 * before bind() and invoked manually with synthetic contentRect entries.
 * Timers are real; tests await the 150ms debounce where needed.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { withDom } from './fixtures/dom.mjs';

const { ResizeManager } = await import('../web/ui/resize.mjs');

/** Recording client + cursor fakes. */
function fakes() {
  return {
    resizes: [],
    sendResize(w, h) { this.resizes.push({ w, h }); },
    cursorResizes: 0,
    resize() { this.cursorResizes++; },
  };
}

/**
 * Install a ResizeObserver stub that records instances and lets tests fire
 * the callback manually. Restores the previous global afterwards.
 */
function stubResizeObserver(t) {
  const saved = globalThis.ResizeObserver;
  const instances = [];
  globalThis.ResizeObserver = class {
    constructor(cb) { this.cb = cb; this.observed = []; this.disconnected = false; instances.push(this); }
    observe(el) { this.observed.push(el); }
    unobserve() {}
    disconnect() { this.disconnected = true; }
  };
  t.after(() => { globalThis.ResizeObserver = saved; });
  return instances;
}

/** Build video + container elements with a stubbed bounding rect. */
function buildElements(document, w = 960, h = 540) {
  const container = document.createElement('div');
  const video = document.createElement('video');
  video.getBoundingClientRect = () => ({ left: 0, top: 0, width: w, height: h });
  container.appendChild(video);
  document.body.appendChild(container);
  return { container, video };
}

/** Fire the observer callback with one contentRect entry. */
function fireResize(instance, w, h) {
  instance.cb([{ contentRect: { width: w, height: h } }]);
}

// ── auto mode: observer-driven resize ───────────────────────────────────────────

test('auto mode debounces observer entries and sends even compositor px', async (t) => {
  const { document } = withDom(t);
  const roInstances = stubResizeObserver(t);
  const f = fakes();
  const { container, video } = buildElements(document);
  const mgr = new ResizeManager(video, container, f, f);
  mgr.bind();

  assert.equal(roInstances.length, 1);
  assert.deepEqual(roInstances[0].observed, [video], 'observes the video element');

  // 960x540 CSS at dpr=1 → already even; debounce 150ms.
  fireResize(roInstances[0], 960, 540);
  assert.deepEqual(f.resizes, [], 'nothing sent before the debounce elapses');
  await new Promise(r => setTimeout(r, 200));
  assert.deepEqual(f.resizes, [{ w: 960, h: 540 }]);
  assert.equal(f.cursorResizes, 1, 'cursor redrawn after resize');

  // Rapid successive resizes collapse to the last one.
  fireResize(roInstances[0], 800, 600);
  fireResize(roInstances[0], 1280, 720);
  await new Promise(r => setTimeout(r, 200));
  assert.deepEqual(f.resizes.at(-1), { w: 1280, h: 720 });
});

test('odd dimensions are rounded down to even', async (t) => {
  const { document } = withDom(t);
  const roInstances = stubResizeObserver(t);
  const f = fakes();
  const { container, video } = buildElements(document);
  new ResizeManager(video, container, f, f).bind();

  fireResize(roInstances[0], 961, 541); // & ~1 → 960, 540
  await new Promise(r => setTimeout(r, 200));
  assert.deepEqual(f.resizes, [{ w: 960, h: 540 }]);
});

test('zero-size observations are not sent', async (t) => {
  const { document } = withDom(t);
  const roInstances = stubResizeObserver(t);
  const f = fakes();
  const { container, video } = buildElements(document);
  new ResizeManager(video, container, f, f).bind();

  fireResize(roInstances[0], 0, 0);
  await new Promise(r => setTimeout(r, 200));
  assert.deepEqual(f.resizes, []);
});

test('fixed mode ignores observer entries', async (t) => {
  const { document } = withDom(t);
  const roInstances = stubResizeObserver(t);
  const f = fakes();
  const { container, video } = buildElements(document);
  const mgr = new ResizeManager(video, container, f, f);
  mgr.bind();
  mgr.setFixedMode(1280, 720);
  f.resizes.length = 0;

  fireResize(roInstances[0], 640, 480);
  await new Promise(r => setTimeout(r, 200));
  assert.deepEqual(f.resizes, [], 'observer is inert in fixed mode');
});

// ── mode switching ───────────────────────────────────────────────────────────────

test('setFixedMode sizes the container 1:1 and sends immediately', (t) => {
  const { document } = withDom(t);
  stubResizeObserver(t);
  const f = fakes();
  const { container, video } = buildElements(document);
  const mgr = new ResizeManager(video, container, f, f);
  mgr.bind();

  mgr.setFixedMode(1921, 1081); // odd input rounded to even
  assert.equal(mgr.mode, 'fixed');
  assert.equal(container.style.width, '1920px');
  assert.equal(container.style.height, '1080px');
  assert.deepEqual(f.resizes, [{ w: 1920, h: 1080 }]);
});

test('setAutoMode clears the fixed size and re-sends the current rect', (t) => {
  const { document } = withDom(t);
  stubResizeObserver(t);
  const f = fakes();
  const { container, video } = buildElements(document, 1024, 768);
  const mgr = new ResizeManager(video, container, f, f);
  mgr.bind();

  mgr.setFixedMode(800, 600);
  mgr.setAutoMode();
  assert.equal(mgr.mode, 'auto');
  assert.equal(container.style.width, '');
  assert.equal(container.style.height, '');
  assert.deepEqual(f.resizes.at(-1), { w: 1024, h: 768 }, 'current rect re-sent on return to auto');
});

// ── sendCurrentSize ──────────────────────────────────────────────────────────────

test('sendCurrentSize in fixed mode re-sends the locked size', (t) => {
  const { document } = withDom(t);
  stubResizeObserver(t);
  const f = fakes();
  const { container, video } = buildElements(document);
  const mgr = new ResizeManager(video, container, f, f);

  mgr.setFixedMode(640, 480);
  f.resizes.length = 0;
  mgr.sendCurrentSize();
  assert.deepEqual(f.resizes, [{ w: 640, h: 480 }]);
});

test('sendCurrentSize in auto mode with a zero rect sends nothing', (t) => {
  const { document } = withDom(t);
  stubResizeObserver(t);
  const f = fakes();
  const { container, video } = buildElements(document);
  video.getBoundingClientRect = () => ({ left: 0, top: 0, width: 0, height: 0 });
  const mgr = new ResizeManager(video, container, f, f);

  mgr.sendCurrentSize();
  assert.deepEqual(f.resizes, []);
});

// ── unbind ───────────────────────────────────────────────────────────────────────

test('unbind disconnects the observer and cancels pending debounces', async (t) => {
  const { document } = withDom(t);
  const roInstances = stubResizeObserver(t);
  const f = fakes();
  const { container, video } = buildElements(document);
  const mgr = new ResizeManager(video, container, f, f);
  mgr.bind();

  fireResize(roInstances[0], 960, 540); // schedules a debounce
  mgr.unbind();
  await new Promise(r => setTimeout(r, 200));

  assert.equal(roInstances[0].disconnected, true);
  assert.deepEqual(f.resizes, [], 'pending resize cancelled by unbind');
});

// ── UI-scale awareness ───────────────────────────────────────────────────────────

test('uiScaleAware sends CSS pixels instead of physical pixels', (t) => {
  const { document } = withDom(t);
  stubResizeObserver(t);
  const f = fakes();
  const { container, video } = buildElements(document, 960, 540);
  // Simulate a HiDPI display: dpr 2 would double the compositor size.
  Object.defineProperty(globalThis, 'devicePixelRatio', { value: 2, configurable: true });
  t.after(() => { delete globalThis.devicePixelRatio; });

  const mgr = new ResizeManager(video, container, f, f);
  mgr.setUiScaleAware(true);
  assert.deepEqual(f.resizes.at(-1), { w: 960, h: 540 }, 'CSS pixels, not 1920x1080');

  mgr.setUiScaleAware(false);
  assert.deepEqual(f.resizes.at(-1), { w: 1920, h: 1080 }, 'physical pixels when scale-aware is off');
});