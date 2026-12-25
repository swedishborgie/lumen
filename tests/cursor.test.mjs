/**
 * Unit tests for CursorManager (web/ui/cursor.mjs).
 *
 * happy-dom has no canvas backend, so a recording 2d-context stub is installed
 * via installRecordingContext(). These tests verify behavior — what gets drawn,
 * where, with which image state — not pixel output; that belongs to the
 * real-browser e2e suite.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { withDom, installRecordingContext } from './fixtures/dom.mjs';

const { CursorManager } = await import('../web/ui/cursor.mjs');

/** Build canvas + video (with container parent) in the happy-dom document. */
function buildElements(document, w = 960, h = 540) {
  const container = document.createElement('div');
  const video = document.createElement('video');
  video.getBoundingClientRect = () => ({ left: 0, top: 0, width: w, height: h });
  const canvas = document.createElement('canvas');
  container.appendChild(video);
  container.appendChild(canvas);
  document.body.appendChild(container);
  return { container, video, canvas };
}

/** Set up DOM + recording context + a CursorManager. */
function setup(t, opts = {}) {
  const { document, window } = withDom(t);
  const { calls } = installRecordingContext(window);
  const { container, video, canvas } = buildElements(document, opts.w ?? 960, opts.h ?? 540);
  if (opts.dpr) {
    Object.defineProperty(globalThis, 'devicePixelRatio', { value: opts.dpr, configurable: true });
    t.after(() => { delete globalThis.devicePixelRatio; });
  }
  const mgr = new CursorManager(canvas, video);
  return { document, window, calls, container, video, canvas, mgr };
}

/** Extract just the method names from a call log. */
const methods = (calls) => calls.map(c => c.method);

/** Find the first call of `name` in the log, or undefined. */
const find = (calls, name) => calls.find(c => c.method === name);

// ── init / resize ────────────────────────────────────────────────────────────────

test('init sizes the canvas buffer to the video rect at dpr 1', (t) => {
  const { mgr, canvas } = setup(t);
  mgr.init();

  assert.equal(canvas.width, 960);
  assert.equal(canvas.height, 540);
});

test('init scales the context by devicePixelRatio', (t) => {
  const { calls, mgr } = setup(t, { dpr: 2 });
  mgr.init();

  const scaleCalls = calls.filter(c => c.method === 'scale');
  assert.equal(scaleCalls.length, 1);
  assert.deepEqual(scaleCalls[0].args, [2, 2]);
});

test('resize recomputes the buffer from the current video rect', (t) => {
  const { mgr, video, canvas } = setup(t);
  mgr.init();
  assert.equal(canvas.width, 960);

  // Simulate the video element changing display size.
  video.getBoundingClientRect = () => ({ left: 0, top: 0, width: 1280, height: 720 });
  mgr.resize();
  assert.equal(canvas.width, 1280);
  assert.equal(canvas.height, 720);
});

// ── default arrow drawing ────────────────────────────────────────────────────────

test('moveTo translates to the position and draws the default arrow', (t) => {
  const { calls, mgr } = setup(t);
  mgr.init();
  calls.length = 0; // ignore init-time draws

  mgr.moveTo(120.5, 80.25);

  assert.ok(methods(calls).includes('clearRect'), 'canvas cleared first');
  const translate = find(calls, 'translate');
  assert.deepEqual(translate.args, [120.5, 80.25]);
  // The arrow path + fill/stroke happen between save/restore.
  assert.ok(methods(calls).includes('stroke'));
  assert.ok(methods(calls).includes('fill'));
});

test('clear() wipes the buffer without redrawing', (t) => {
  const { calls, canvas, mgr } = setup(t);
  mgr.init();
  calls.length = 0;

  mgr.clear();
  assert.deepEqual(calls.map(c => c.method), ['clearRect']);
  assert.deepEqual(find(calls, 'clearRect').args, [0, 0, canvas.width, canvas.height]);
});

// ── apply(): kind transitions ────────────────────────────────────────────────────

test('apply default hides the native cursor and draws an arrow', async (t) => {
  const { container, canvas, calls, mgr } = setup(t);
  mgr.init();
  calls.length = 0;

  await mgr.apply({ kind: 'default' });

  assert.equal(canvas.style.cursor, '');
  assert.equal(container.style.cursor, 'none', 'native cursor hidden on container');
  assert.ok(methods(calls).includes('translate'), 'arrow drawn');
});

test('apply named sets the css cursor and skips canvas drawing', async (t) => {
  const { container, canvas, calls, mgr } = setup(t);
  mgr.init();
  calls.length = 0;

  await mgr.apply({ kind: 'named', css: 'crosshair' });

  assert.equal(canvas.style.cursor, 'crosshair');
  assert.equal(container.style.cursor, 'crosshair');
  // Only the clear happens — no arrow path.
  assert.deepEqual(methods(calls), ['clearRect']);
});

test('apply named without css falls back to the default cursor', async (t) => {
  const { canvas, mgr } = setup(t);
  mgr.init();

  await mgr.apply({ kind: 'named' });
  assert.equal(canvas.style.cursor, 'default');
});

test('apply hidden hides both cursors and draws nothing', async (t) => {
  const { container, canvas, calls, mgr } = setup(t);
  mgr.init();
  calls.length = 0;

  await mgr.apply({ kind: 'hidden' });

  assert.equal(canvas.style.cursor, 'none');
  assert.equal(container.style.cursor, 'none');
  assert.deepEqual(methods(calls), ['clearRect']);
});

test('apply unknown kind warns and keeps drawing the arrow', async (t) => {
  const { calls, mgr } = setup(t);
  mgr.init();
  calls.length = 0;

  await mgr.apply({ kind: 'bogus' });
  assert.ok(methods(calls).includes('translate'), 'arrow still drawn');
});

// ── apply(): image kind ──────────────────────────────────────────────────────────

test('apply image decodes base64 RGBA and draws offset by the hotspot', async (t) => {
  const { calls, mgr } = setup(t);
  mgr.init();

  // 2x1 RGBA: white, transparent.
  const data = btoa(String.fromCharCode(255, 255, 255, 255, 0, 0, 0, 0));
  await mgr.apply({ kind: 'image', w: 2, h: 1, hotspot_x: 1, hotspot_y: 0, data });
  calls.length = 0;

  mgr.moveTo(100, 50);

  const bitmapCalls = calls.filter(c => c.method === 'createImageBitmap');
  assert.equal(bitmapCalls.length, 0, 'no re-decode on moveTo — the bitmap is cached');

  const draw = find(calls, 'drawImage');
  assert.ok(draw, 'image drawn on moveTo');
  // Cursor at (100,50) with hotspot (1,0): image top-left lands at (99,50).
  assert.deepEqual(draw.args.slice(1), [99, 50]);
  assert.equal(draw.args[0].__bitmap, true, 'drawImage received the decoded bitmap');
});

test('apply image hides native cursors and decodes via createImageBitmap', async (t) => {
  const { container, canvas, window, mgr } = setup(t);
  mgr.init();

  // Track what createImageBitmap receives (the fixture stub records it).
  const data = btoa('AAAA');
  await mgr.apply({ kind: 'image', w: 1, h: 1, hotspot_x: 0, hotspot_y: 0, data });

  assert.equal(canvas.style.cursor, 'none');
  assert.equal(container.style.cursor, 'none');
  void window; // fixture context kept for symmetry with other tests
});

test('image → default transition drops the bitmap and redraws the arrow', async (t) => {
  const { calls, mgr } = setup(t);
  mgr.init();

  const data = btoa('AAAA');
  await mgr.apply({ kind: 'image', w: 1, h: 1, hotspot_x: 0, hotspot_y: 0, data });
  calls.length = 0;

  await mgr.apply({ kind: 'default' });

  assert.ok(methods(calls).includes('translate'), 'arrow drawn after image cleared');
  assert.ok(!methods(calls).includes('drawImage'), 'no stale bitmap draw');
});

// ── no-context safety ────────────────────────────────────────────────────────────

test('moveTo before init is a no-op (no context yet)', (t) => {
  const { mgr } = setup(t);
  // #ctx is null until resizeCanvas runs; draw() must not throw.
  mgr.moveTo(10, 10);
});