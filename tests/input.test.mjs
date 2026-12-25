/**
 * Unit tests for InputHandler (web/ui/input.mjs).
 *
 * Runs against a real happy-dom document via withDom. The video element lives
 * inside a container (InputHandler binds pointer events to the parent), its
 * bounding rect is stubbed for coordinate mapping, and the client/cursor are
 * recording fakes. Covers keyboard forwarding + stuck-key recovery, pointer
 * motion/button dispatch (absolute and locked), wheel delta-mode conversion,
 * Mac Mode scancode swapping, and touch-event suppression.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { withDom } from './fixtures/dom.mjs';

const { InputHandler } = await import('../web/ui/input.mjs');

/** Recording client fake: every sendInput payload lands in `sent`. */
function fakeClient() {
  return { sent: [], sendInput(msg) { this.sent.push(msg); } };
}

/** Recording cursor fake. */
function fakeCursor() {
  return { moves: [], moveTo(x, y) { this.moves.push({ x, y }); }, resize() {} };
}

/** Flatten recorded messages to `type:field=value,...` strings for comparison. */
function trace(sent) {
  return sent.map(m => {
    const parts = [m.type];
    // Fixed key order so expectations are unambiguous.
    for (const k of ['scancode', 'btn', 'state', 'x', 'y', 'dx', 'dy', 'source']) {
      if (m[k] !== undefined) parts.push(`${k}=${m[k]}`);
    }
    return parts.join(':');
  });
}

/**
 * Build a video element inside a container with a fixed bounding rect.
 * @param {Document} document
 * @param {{ w?: number, h?: number, vw?: number, vh?: number }} opts
 */
function buildVideo(document, { w = 960, h = 540, vw = 1920, vh = 1080 } = {}) {
  const container = document.createElement('div');
  const video = document.createElement('video');
  video.videoWidth = vw;
  video.videoHeight = vh;
  video.getBoundingClientRect = () => ({ left: 0, top: 0, width: w, height: h, right: w, bottom: h });
  container.appendChild(video);
  document.body.appendChild(container);
  return { container, video };
}

/** Dispatch a PointerEvent on the given target with the supplied init. */
function pointer(target, type, init = {}) {
  const e = new globalThis.window.PointerEvent(type, { bubbles: true, cancelable: true, ...init });
  target.dispatchEvent(e);
  return e;
}

/** Dispatch a KeyboardEvent on the video element. */
function key(video, type, init) {
  video.dispatchEvent(new globalThis.window.KeyboardEvent(type, { bubbles: true, cancelable: true, ...init }));
}

// ── keyboard forwarding ──────────────────────────────────────────────────────────

test('keydown/keyup forward scancodes; repeats and unknown codes are dropped', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { video } = buildVideo(document);
  new InputHandler(video, client, fakeCursor()).bind();

  key(video, 'keydown', { code: 'KeyA' });
  key(video, 'keydown', { code: 'KeyA', repeat: true }); // browser auto-repeat: ignored
  key(video, 'keydown', { code: 'FnUnknown' });          // not in KEY_MAP: dropped
  key(video, 'keyup', { code: 'KeyA' });

  assert.deepEqual(trace(client.sent), ['keyboard_key:scancode=30:state=1', 'keyboard_key:scancode=30:state=0']);
});

test('window blur releases all held keys', (t) => {
  const { document, window } = withDom(t);
  const client = fakeClient();
  const { video } = buildVideo(document);
  new InputHandler(video, client, fakeCursor()).bind();

  key(video, 'keydown', { code: 'KeyB' }); // scancode 48 held
  window.dispatchEvent(new globalThis.window.Event('blur'));

  assert.ok(trace(client.sent).includes('keyboard_key:scancode=48:state=0'), 'stuck key released on blur');
});

test('visibilitychange to hidden releases all held keys', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { video } = buildVideo(document);
  new InputHandler(video, client, fakeCursor()).bind();

  key(video, 'keydown', { code: 'KeyC' }); // scancode 46 held
  Object.defineProperty(document, 'hidden', { value: true, configurable: true });
  document.dispatchEvent(new globalThis.window.Event('visibilitychange'));

  assert.ok(trace(client.sent).includes('keyboard_key:scancode=46:state=0'));
});

test('unbind stops forwarding events', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { video } = buildVideo(document);
  const handler = new InputHandler(video, client, fakeCursor());
  handler.bind();
  key(video, 'keydown', { code: 'KeyD' });
  handler.unbind(); // unbind also releases held keys (anti-stuck-key)
  key(video, 'keydown', { code: 'KeyD' }); // after unbind: ignored

  assert.deepEqual(trace(client.sent), [
    'keyboard_key:scancode=32:state=1',
    'keyboard_key:scancode=32:state=0', // released by unbind itself
  ]);
});

// ── Mac Mode scancode swapping ───────────────────────────────────────────────────

test('Mac Mode swaps Meta↔Control scancodes', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { video } = buildVideo(document);
  const macModeEl = document.createElement('input');
  macModeEl.type = 'checkbox';
  macModeEl.checked = true;
  document.body.appendChild(macModeEl);

  new InputHandler(video, client, fakeCursor(), null, macModeEl).bind();

  key(video, 'keydown', { code: 'MetaLeft' }); // 125 → 29 (ControlLeft)
  key(video, 'keyup', { code: 'MetaLeft' });
  key(video, 'keydown', { code: 'ControlLeft' }); // 29 → 125 (MetaLeft)

  assert.deepEqual(trace(client.sent), [
    'keyboard_key:scancode=29:state=1',
    'keyboard_key:scancode=29:state=0',
    'keyboard_key:scancode=125:state=1',
  ]);
});

test('Mac Mode synthesises keyup for stuck non-modifier keys when Meta releases', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { video } = buildVideo(document);
  const macModeEl = document.createElement('input');
  macModeEl.type = 'checkbox';
  macModeEl.checked = true;
  document.body.appendChild(macModeEl);

  new InputHandler(video, client, fakeCursor(), null, macModeEl).bind();

  // Cmd+C: macOS swallows the keyup for C. Simulate: press Meta, press C,
  // release Meta — the handler must synthesise C's keyup.
  key(video, 'keydown', { code: 'MetaLeft' });   // → ctrl (29), held
  key(video, 'keydown', { code: 'KeyC' });       // 46 held
  key(video, 'keyup', { code: 'MetaLeft' });     // releases 29 + synthesises 46 up

  const tr = trace(client.sent);
  assert.ok(tr.includes('keyboard_key:scancode=46:state=0'), 'stuck C released when Meta lifted');
});

// ── pointer motion (unlocked) ────────────────────────────────────────────────────

test('pointermove sends absolute compositor coords and moves the drawn cursor', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const cursor = fakeCursor();
  const { container, video } = buildVideo(document); // 960x540 element, 1920x1080 stream → scale 2
  new InputHandler(video, client, cursor).bind();

  pointer(container, 'pointermove', { clientX: 480, clientY: 270 });

  assert.deepEqual(trace(client.sent), ['pointer_motion:x=960:y=540']);
  assert.deepEqual(cursor.moves, [{ x: 480, y: 270 }], 'cursor drawn at CSS-pixel position');
});

test('coords clamp to the compositor surface', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { container, video } = buildVideo(document);
  new InputHandler(video, client, fakeCursor()).bind();

  pointer(container, 'pointermove', { clientX: -100, clientY: -100 });
  pointer(container, 'pointermove', { clientX: 5000, clientY: 5000 });

  const msgs = client.sent.filter(m => m.type === 'pointer_motion');
  assert.deepEqual(msgs[0], { type: 'pointer_motion', x: 0, y: 0 });
  assert.deepEqual(msgs[1], { type: 'pointer_motion', x: 1919, y: 1079 });
});

// ── pointer lock (relative motion) ───────────────────────────────────────────────

test('locked pointermove sends unclamped relative deltas but clamps the virtual cursor', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const cursor = fakeCursor();
  const { container, video } = buildVideo(document); // scale 2
  const handler = new InputHandler(video, client, cursor);
  handler.bind();

  handler.onPointerLockAcquired(1920, 1080); // virtual cursor starts at centre (960, 540)
  client.sent.length = 0;

  pointer(container, 'pointermove', { movementX: 10, movementY: -5 });
  assert.deepEqual(trace(client.sent), ['pointer_motion_relative:dx=20:dy=-10']);

  // Drive the virtual cursor past the right edge: deltas stay raw, position clamps.
  client.sent.length = 0;
  for (let i = 0; i < 200; i++) {
    pointer(container, 'pointermove', { movementX: 50, movementY: 0 });
  }
  const rel = client.sent.filter(m => m.type === 'pointer_motion_relative');
  assert.ok(rel.every(m => m.dx === 100), 'relative deltas never clamped');
  assert.equal(handler.getMousePos().x, 1919, 'virtual cursor clamped to vw-1');
});

test('onPointerLockAcquired centres the drawn cursor', (t) => {
  const { document } = withDom(t);
  const cursor = fakeCursor();
  const { video } = buildVideo(document);
  const handler = new InputHandler(video, fakeClient(), cursor);

  handler.onPointerLockAcquired(1920, 1080);
  // Compositor centre (960,540) → display coords: 960/2=480, 540/2=270.
  assert.deepEqual(cursor.moves, [{ x: 480, y: 270 }]);
});

// ── pointer buttons ──────────────────────────────────────────────────────────────

test('pointerdown sends motion+button; pointerup releases', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { container, video } = buildVideo(document);
  new InputHandler(video, client, fakeCursor()).bind();

  pointer(container, 'pointerdown', { button: 0, clientX: 100, clientY: 100 });
  pointer(container, 'pointerup', { button: 0 });

  assert.deepEqual(trace(client.sent), [
    'pointer_motion:x=200:y=200',
    'pointer_button:btn=272:state=1',
    'pointer_button:btn=272:state=0',
  ]);
});

test('unknown button codes are dropped', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { container, video } = buildVideo(document);
  new InputHandler(video, client, fakeCursor()).bind();

  pointer(container, 'pointerdown', { button: 9 });
  assert.deepEqual(client.sent, []);
});

test('touch pointer events are dropped while touch is active', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { container, video } = buildVideo(document);
  const handler = new InputHandler(video, client, fakeCursor());
  handler.bind();
  handler.setTouchActive(true);

  pointer(container, 'pointermove', { pointerType: 'touch', clientX: 10, clientY: 10 });
  pointer(container, 'pointerdown', { pointerType: 'touch', button: 0 });
  assert.deepEqual(client.sent, [], 'touch pointer events belong to TouchHandler');

  handler.setTouchActive(false);
  pointer(container, 'pointermove', { pointerType: 'touch', clientX: 10, clientY: 10 });
  assert.equal(client.sent.length, 1, 'mouse-shaped touch events pass when suppression is off');
});

// ── wheel ────────────────────────────────────────────────────────────────────────

test('wheel pixel mode passes deltas through as continuous axis', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { container, video } = buildVideo(document);
  new InputHandler(video, client, fakeCursor()).bind();

  container.dispatchEvent(new globalThis.window.WheelEvent('wheel', {
    bubbles: true, cancelable: true, deltaX: 0, deltaY: 120, deltaMode: 0,
  }));

  assert.deepEqual(client.sent, [{ type: 'pointer_axis', x: 0, y: 120, source: 'continuous', v120_x: 0, v120_y: 0 }]);
});

test('wheel line mode converts to pixels and computes v120', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { container, video } = buildVideo(document);
  new InputHandler(video, client, fakeCursor()).bind();

  // Classic mouse: 3 lines per notch → deltaY 3.
  container.dispatchEvent(new globalThis.window.WheelEvent('wheel', {
    bubbles: true, cancelable: true, deltaX: 0, deltaY: 3, deltaMode: 1,
  }));

  assert.deepEqual(client.sent, [{ type: 'pointer_axis', x: 0, y: 60, source: 'wheel', v120_x: 0, v120_y: 120 }]);
});

test('wheel page mode uses sign*120 for v120 and 800px steps', (t) => {
  const { document } = withDom(t);
  const client = fakeClient();
  const { container, video } = buildVideo(document);
  new InputHandler(video, client, fakeCursor()).bind();

  container.dispatchEvent(new globalThis.window.WheelEvent('wheel', {
    bubbles: true, cancelable: true, deltaX: -1, deltaY: 2, deltaMode: 2,
  }));

  assert.deepEqual(client.sent, [{ type: 'pointer_axis', x: -800, y: 1600, source: 'wheel', v120_x: -120, v120_y: 120 }]);
});

// ── user gesture callback ─────────────────────────────────────────────────────────

test('first keydown and pointerdown invoke onUserGesture', (t) => {
  const { document } = withDom(t);
  let gestures = 0;
  const { container, video } = buildVideo(document);
  new InputHandler(video, fakeClient(), fakeCursor(), () => { gestures++; }).bind();

  key(video, 'keydown', { code: 'KeyA' });
  pointer(container, 'pointerdown', { button: 0 });

  assert.equal(gestures, 2);
});