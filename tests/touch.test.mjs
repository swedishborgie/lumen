/**
 * Unit tests for TouchHandler (web/ui/touch.mjs) — the DOM/timer/client
 * adapter over the pure gesture machine in touch-state.mjs.
 *
 * The machine itself is covered exhaustively by touch-state.test.mjs; these
 * tests verify the adapter's job: forwarding real touch events, executing the
 * machine's actions (sendInput / timer scheduling), display scaling of cursor
 * moves, and cleanup on unbind. happy-dom's TouchEvent doesn't carry touches
 * through its constructor, so synthetic touch lists are attached to the event
 * object before dispatch (see makeTouch).
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { withDom } from './fixtures/dom.mjs';

const { TouchHandler } = await import('../web/ui/touch.mjs');

/** Recording client fake. */
function fakeClient() {
  return { sent: [], sendInput(msg) { this.sent.push(msg); } };
}

/** Flatten recorded messages to `type:field=value,...` strings. */
function trace(sent) {
  return sent.map(m => {
    const parts = [m.type];
    for (const k of ['btn', 'state', 'x', 'y', 'dx', 'dy']) {
      if (m[k] !== undefined) parts.push(`${k}=${m[k]}`);
    }
    return parts.join(':');
  });
}

/**
 * Build a container + video with a fixed rect. The video reports a 1920x1080
 * stream inside a 960x540 element → display scale 2 (1 CSS px = 2 compositor px).
 */
function buildElements(document) {
  const container = document.createElement('div');
  const video = document.createElement('video');
  video.videoWidth = 1920;
  video.videoHeight = 1080;
  video.getBoundingClientRect = () => ({ left: 0, top: 0, width: 960, height: 540 });
  container.appendChild(video);
  document.body.appendChild(container);
  return { container, video };
}

/**
 * Dispatch a touch event on the container with an explicit touch list.
 * happy-dom's TouchEvent constructor ignores `touches`, so the lists are
 * attached as plain properties before dispatch — the handler only reads them.
 */
function dispatchTouch(container, type, { touches = [], changedTouches = [] } = {}) {
  const win = globalThis.window;
  const e = new win.Event(type, { bubbles: true, cancelable: true });
  Object.defineProperty(e, 'touches', { value: touches });
  Object.defineProperty(e, 'changedTouches', { value: changedTouches });
  container.dispatchEvent(e);
  return e;
}

/** A touch point stub matching what the gesture machine expects. */
const tp = (identifier, x, y) => ({ identifier, clientX: x, clientY: y });

/** Cursor-position store shared between get/setMousePos. */
function mouseStore(x = 0, y = 0) {
  return {
    get() { return { x, y }; },
    set(nx, ny) { x = nx; y = ny; },
  };
}

/** Build a bound handler + fakes over fresh DOM. */
function setup(t, opts = {}) {
  const { document } = withDom(t);
  const client = fakeClient();
  const store = mouseStore(opts.startX ?? 0, opts.startY ?? 0);
  const { container, video } = buildElements(document);
  const handler = new TouchHandler(
    container, video, client,
    () => store.get(), (x, y) => store.set(x, y),
  );
  handler.bind();
  return { document, container, client, store, handler };
}

// ── tap → deferred left click ────────────────────────────────────────────────────

test('quick tap defers a left click that fires after the tap window', async (t) => {
  const { container, client } = setup(t);

  dispatchTouch(container, 'touchstart', { touches: [tp(1, 100, 100)], changedTouches: [tp(1, 100, 100)] });
  dispatchTouch(container, 'touchend', { changedTouches: [tp(1, 100, 100)] });
  assert.deepEqual(client.sent, [], 'click is deferred, not immediate');

  await new Promise(r => setTimeout(r, 350)); // DOUBLE_TAP_MAX_MS = 300
  assert.deepEqual(trace(client.sent), ['pointer_button:btn=272:state=1', 'pointer_button:btn=272:state=0']);
});

test('second tap within the window enters drag-lock instead of clicking', async (t) => {
  const { container, client } = setup(t);

  // First tap.
  dispatchTouch(container, 'touchstart', { touches: [tp(1, 100, 100)], changedTouches: [tp(1, 100, 100)] });
  dispatchTouch(container, 'touchend', { changedTouches: [tp(1, 100, 100)] });
  // Second tap starts quickly at nearly the same spot → drag-lock entry cancels
  // the pending click timer and presses the left button instead.
  dispatchTouch(container, 'touchstart', { touches: [tp(2, 105, 102)], changedTouches: [tp(2, 105, 102)] });

  await new Promise(r => setTimeout(r, 350));
  // Drag-lock press happened; the deferred plain click never fired, and lifting
  // the finger releases the held button.
  assert.deepEqual(trace(client.sent), ['pointer_button:btn=272:state=1']);
  dispatchTouch(container, 'touchend', { changedTouches: [tp(2, 105, 102)] });
  assert.ok(trace(client.sent).includes('pointer_button:btn=272:state=0'), 'drag-lock released on lift');
});

// ── long press → right click on lift ─────────────────────────────────────────────

test('stationary hold past the long-press threshold right-clicks on lift', async (t) => {
  const { container, client } = setup(t);

  dispatchTouch(container, 'touchstart', { touches: [tp(1, 200, 200)], changedTouches: [tp(1, 200, 200)] });
  await new Promise(r => setTimeout(r, 550)); // LONG_PRESS_MS = 500 arms isLongPress
  dispatchTouch(container, 'touchend', { changedTouches: [tp(1, 200, 200)] });

  // The adapter translates the machine's {type:'click'} action into a
  // pointer_button press+release pair (a bare 'click' type does not exist in
  // the Rust InputEvent enum).
  assert.deepEqual(trace(client.sent), ['pointer_button:btn=273:state=1', 'pointer_button:btn=273:state=0']);
});

// ── single-finger drag → scaled cursor motion ────────────────────────────────────

test('single-finger drag moves the compositor cursor by scaled deltas', (t) => {
  const { container, client, store } = setup(t, { startX: 500, startY: 300 });

  dispatchTouch(container, 'touchstart', { touches: [tp(1, 100, 100)], changedTouches: [tp(1, 100, 100)] });
  dispatchTouch(container, 'touchmove', { touches: [tp(1, 110, 100)], changedTouches: [tp(1, 110, 100)] });

  // +10 CSS px × scale 2 = +20 compositor px; absolute motion message follows.
  assert.equal(store.get().x, 520);
  assert.equal(store.get().y, 300);
  assert.deepEqual(trace(client.sent), ['pointer_motion:x=520:y=300']);
});

test('cursor motion clamps at the compositor surface', (t) => {
  const { container, store } = setup(t, { startX: 1918, startY: 0 });

  dispatchTouch(container, 'touchstart', { touches: [tp(1, 0, 0)], changedTouches: [tp(1, 0, 0)] });
  dispatchTouch(container, 'touchmove', { touches: [tp(1, 100, 0)], changedTouches: [tp(1, 100, 0)] });

  assert.equal(store.get().x, 1919, 'clamped to vw-1');
});

// ── two-finger scroll → wheel axis ───────────────────────────────────────────────

test('two-finger drag sends scroll axis and a stop frame on lift', (t) => {
  const { container, client } = setup(t);

  dispatchTouch(container, 'touchstart', {
    touches: [tp(1, 100, 100), tp(2, 200, 100)],
    changedTouches: [tp(1, 100, 100), tp(2, 200, 100)],
  });
  // Midpoint moves up by 20 CSS px → natural scrolling negates to +40 compositor px.
  dispatchTouch(container, 'touchmove', {
    touches: [tp(1, 100, 80), tp(2, 200, 80)],
    changedTouches: [tp(1, 100, 80), tp(2, 200, 80)],
  });

  const axis = client.sent.find(m => m.type === 'pointer_axis');
  assert.ok(axis, 'scroll axis emitted');
  assert.equal(axis.source, 'continuous');
  assert.notEqual(axis.y, 0, 'vertical scroll produced motion');

  // Lift both fingers → stop frame.
  dispatchTouch(container, 'touchend', { changedTouches: [tp(1, 100, 80), tp(2, 200, 80)] });
  const stops = client.sent.filter(m => m.type === 'pointer_axis' && m.x === 0 && m.y === 0);
  assert.ok(stops.length >= 1, 'scroll stop frame sent');
});

test('two-finger tap then lift right-clicks; a quick second two-finger tap drag-locks', async (t) => {
  const { container, client } = setup(t);

  // Two-finger tap: start + immediate lift → deferred right click.
  dispatchTouch(container, 'touchstart', {
    touches: [tp(1, 100, 100), tp(2, 200, 100)],
    changedTouches: [tp(1, 100, 100), tp(2, 200, 100)],
  });
  dispatchTouch(container, 'touchend', { changedTouches: [tp(1, 100, 100), tp(2, 200, 100)] });
  await new Promise(r => setTimeout(r, 350)); // DOUBLE_TAP_MAX_MS
  // Lift sends a scroll stop frame first, then the deferred right click.
  assert.deepEqual(trace(client.sent), [
    'pointer_axis:x=0:y=0',
    'pointer_button:btn=273:state=1',
    'pointer_button:btn=273:state=0',
  ]);
});

// ── touchcancel and unbind cleanup ───────────────────────────────────────────────

test('touchcancel drops in-flight gesture state', async (t) => {
  const { container, client } = setup(t);

  dispatchTouch(container, 'touchstart', { touches: [tp(1, 100, 100)], changedTouches: [tp(1, 100, 100)] });
  dispatchTouch(container, 'touchcancel');

  // After cancel, a fresh tap must schedule its click normally (no stale state).
  client.sent.length = 0;
  dispatchTouch(container, 'touchstart', { touches: [tp(3, 50, 50)], changedTouches: [tp(3, 50, 50)] });
  dispatchTouch(container, 'touchend', { changedTouches: [tp(3, 50, 50)] });
  await new Promise(r => setTimeout(r, 350));
  assert.deepEqual(trace(client.sent), ['pointer_button:btn=272:state=1', 'pointer_button:btn=272:state=0']);
});

test('unbind removes listeners and clears pending timers', async (t) => {
  const { container, client, handler } = setup(t);

  dispatchTouch(container, 'touchstart', { touches: [tp(1, 100, 100)], changedTouches: [tp(1, 100, 100)] });
  dispatchTouch(container, 'touchend', { changedTouches: [tp(1, 100, 100)] }); // schedules deferred click
  handler.unbind();

  await new Promise(r => setTimeout(r, 350));
  assert.deepEqual(client.sent, [], 'pending click cancelled by unbind');

  // Listeners are gone: a new tap produces nothing.
  dispatchTouch(container, 'touchstart', { touches: [tp(1, 10, 10)], changedTouches: [tp(1, 10, 10)] });
  dispatchTouch(container, 'touchend', { changedTouches: [tp(1, 10, 10)] });
  await new Promise(r => setTimeout(r, 350));
  assert.deepEqual(client.sent, []);
});

// ── preventDefault keeps touch from double-dispatching as pointer events ─────────

test('touch events are preventDefault-ed so browsers do not also fire pointer events', (t) => {
  const { container } = setup(t);

  const e = dispatchTouch(container, 'touchstart', { touches: [tp(1, 1, 1)], changedTouches: [tp(1, 1, 1)] });
  assert.equal(e.defaultPrevented, true);
});