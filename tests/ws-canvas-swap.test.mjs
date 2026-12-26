/**
 * Regression tests for the WS-fallback canvas swap.
 *
 * When the WebSocket fallback activates, LumenUI replaces the <video> element
 * with a <canvas>. Every consumer that held a reference to the video element
 * (InputHandler's keydown/keyup listeners, CursorManager's rect-based sizing,
 * TouchHandler's scale source, ResizeManager's observer) must be retargeted at
 * the canvas — otherwise keyboard input dies and coordinate math divides by a
 * zero-size detached rect.
 *
 * These tests exercise the retarget methods directly (the UI class itself is
 * not exported for unit testing); they assert the invariants that previously
 * broke:
 *   - keydown/keyup still reach the client after the swap;
 *   - coordinate mapping works against a canvas-sized element;
 *   - the ResizeObserver follows the new element.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { withDom } from './fixtures/dom.mjs';

const { InputHandler } = await import('../web/ui/input.mjs');
const { ResizeManager } = await import('../web/ui/resize.mjs');
const { getDisplayScale, toCompositorCoords } = await import('../web/ui/coords.mjs');

/** Recording client fake: every sendInput payload lands in `sent`. */
function fakeClient() {
  return { sent: [], sendInput(msg) { this.sent.push(msg); } };
}

/** Recording cursor fake. */
function fakeCursor() {
  return { moves: [], moveTo(x, y) { this.moves.push({ x, y }); }, resize() {} };
}

/**
 * Build a video element inside a container with a fixed bounding rect.
 * @param {Document} document
 */
function buildVideo(document) {
  const container = document.createElement('div');
  const video = document.createElement('video');
  video.videoWidth = 1920;
  video.videoHeight = 1080;
  video.getBoundingClientRect = () => ({ left: 0, top: 0, width: 960, height: 540, right: 960, bottom: 540 });
  container.appendChild(video);
  document.body.appendChild(container);
  return { container, video };
}

/** Dispatch a KeyboardEvent on the given target. */
function key(target, type, init) {
  target.dispatchEvent(new globalThis.window.KeyboardEvent(type, { bubbles: true, cancelable: true, ...init }));
}

// ── InputHandler retargeting ───────────────────────────────────────────────────

test('keys typed after the canvas swap reach the client via the retargeted canvas', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { container, video } = buildVideo(document);
  const handler = new InputHandler(video, client, fakeCursor());
  handler.bind();

  key(video, 'keydown', { code: 'KeyA' });
  assert.equal(client.sent.length, 1, 'key reaches client while attached');

  // Simulate the WS-fallback swap: replace the video with a canvas. After
  // this, keyboard events land on the canvas (the focused element); without
  // retargeting they never reach the client.
  const canvas = document.createElement('canvas');
  container.replaceChild(canvas, video);
  key(canvas, 'keydown', { code: 'KeyA' });
  assert.equal(client.sent.length, 1, 'canvas not yet listening — keys would be lost');

  // Retargeting fixes it.
  handler.retargetMediaElement(canvas);
  key(canvas, 'keydown', { code: 'KeyA' });
  assert.equal(client.sent.length, 2, 'canvas receives keys after retarget');
});

test('retarget moves keyboard listeners to the new element and back', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { container, video } = buildVideo(document);
  const handler = new InputHandler(video, client, fakeCursor());
  handler.bind();

  const canvas = document.createElement('canvas');
  container.replaceChild(canvas, video);
  handler.retargetMediaElement(canvas);

  key(canvas, 'keydown', { code: 'KeyB' }); // scancode 48
  assert.deepEqual(client.sent.map(m => m.scancode), [48]);

  // Swap back (reconnect path): the video element works again, canvas does not.
  container.replaceChild(video, canvas);
  handler.retargetMediaElement(video);
  key(video, 'keydown', { code: 'KeyB' });
  key(canvas, 'keydown', { code: 'KeyC' }); // stale reference: ignored
  assert.deepEqual(client.sent.map(m => m.scancode), [48, 48], 'second KeyB from restored video');
});

test('retarget is a no-op when not bound or already targeting the element', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { video } = buildVideo(document);
  const handler = new InputHandler(video, client, fakeCursor());
  // Not bound yet: must not throw and must not attach anything.
  handler.retargetMediaElement(document.createElement('canvas'));
  handler.bind();
  handler.retargetMediaElement(video); // already the target
  key(video, 'keydown', { code: 'KeyA' });
  assert.equal(client.sent.length, 1);
});

// ── Coordinate mapping against a canvas ────────────────────────────────────────

test('getDisplayScale falls back to canvas width/height attributes', (t) => {
  const { document } = withDom(t);
  const canvas = document.createElement('canvas');
  canvas.width = 1920;
  canvas.height = 1080;
  canvas.getBoundingClientRect = () => ({ left: 0, top: 0, width: 960, height: 540, right: 960, bottom: 540 });

  const g = getDisplayScale(canvas);
  assert.equal(g.vw, 1920);
  assert.equal(g.vh, 1080);
  assert.equal(g.scaleX, 2);
  assert.equal(g.scaleY, 2);
});

test('toCompositorCoords maps canvas client coords correctly (no NaN/Infinity)', (t) => {
  const { document } = withDom(t);
  const canvas = document.createElement('canvas');
  canvas.width = 1920;
  canvas.height = 1080;
  canvas.getBoundingClientRect = () => ({ left: 0, top: 0, width: 960, height: 540, right: 960, bottom: 540 });

  // Centre of the element → centre of the compositor output.
  const c = toCompositorCoords(canvas, 480, 270);
  assert.equal(c.x, 960);
  assert.equal(c.y, 540);
  // Top-left corner maps to (0,0), not NaN.
  const tl = toCompositorCoords(canvas, 0, 0);
  assert.equal(tl.x, 0);
  assert.equal(tl.y, 0);
});

// ── ResizeManager retargeting ───────────────────────────────────────────────────

test('ResizeManager follows the canvas after retarget', (t) => {
  const { document } = withDom(t);
  // Capture ResizeObserver instances so we can assert what is observed.
  const observed = [];
  const saved = globalThis.ResizeObserver;
  globalThis.ResizeObserver = class {
    constructor(cb) { this.cb = cb; }
    observe(el) { observed.push(el); }
    unobserve() {}
    disconnect() {}
  };
  t.after(() => { globalThis.ResizeObserver = saved; });

  const client = { resizes: [], sendResize(w, h) { this.resizes.push({ w, h }); } };
  const cursor = { resize() {} };
  const container = document.createElement('div');
  const video = document.createElement('video');
  video.getBoundingClientRect = () => ({ left: 0, top: 0, width: 960, height: 540, right: 960, bottom: 540 });
  container.appendChild(video);
  document.body.appendChild(container);

  const resize = new ResizeManager(video, container, client, cursor);
  resize.bind();
  assert.equal(observed.length, 1);
  assert.equal(observed[0], video);

  // Swap to canvas and retarget: observer must now watch the canvas.
  const canvas = document.createElement('canvas');
  canvas.getBoundingClientRect = () => ({ left: 0, top: 0, width: 960, height: 540, right: 960, bottom: 540 });
  container.replaceChild(canvas, video);
  resize.retargetMediaElement(canvas);
  assert.equal(observed.length, 2, 'observer re-attached to the canvas');
  assert.equal(observed[1], canvas);
});