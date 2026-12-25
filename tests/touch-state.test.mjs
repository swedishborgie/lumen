/**
 * Unit tests for the pure touch gesture state machine (web/ui/touch-state.mjs).
 * Time is injected, so tap/long-press/double-tap windows are exact.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  TouchGestureState, BTN_LEFT, BTN_RIGHT,
  TAP_MAX_MS, TAP_MAX_PX, LONG_PRESS_MS, DOUBLE_TAP_MAX_MS, DOUBLE_TAP_MAX_PX,
} from '../web/ui/touch-state.mjs';

/** A controllable clock: start at t0, advance with `tick`. */
function makeClock(t0 = 1000) {
  let now = t0;
  return { now: () => now, tick: (ms) => { now += ms; }, set: (t) => { now = t; } };
}

/** Shorthand touch point. */
const tp = (identifier, x, y) => ({ identifier, clientX: x, clientY: y });

/** Flatten action lists into a readable trace for assertions. */
function trace(actions) {
  return actions.map(a => {
    if (a.type === 'input') return `input:${JSON.stringify(a.obj)}`;
    if (a.type === 'move') return `move:${a.dx},${a.dy}`;
    if (a.type === 'cancel') return `cancel:${a.kind}`;
    if (a.type === 'schedule') return `schedule:${a.kind}:${a.ms}`;
    return JSON.stringify(a);
  });
}

// ── single-finger gestures ─────────────────────────────────────────────────────

test('quick tap schedules a deferred left click and records the tap', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);

  assert.deepEqual(trace(g.handleStart({ touches: [tp(1, 100, 100)], changedTouches: [tp(1, 100, 100)] })),
    ['schedule:long-press:500']);
  clock.tick(TAP_MAX_MS - 1); // still within the tap window
  const end = g.handleEnd({ changedTouches: [tp(1, 100, 100)] });
  assert.deepEqual(trace(end), ['cancel:long-press', 'schedule:click:300']);
  assert.equal(g.lastTapTime, clock.now());
  assert.equal(g.lastTapX, 100);
});

test('tap beyond the movement threshold is a drag, not a click', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);
  g.handleStart({ touches: [tp(1, 100, 100)], changedTouches: [tp(1, 100, 100)] });
  // Move past the threshold: long-press disarms and the move is reported.
  const moves = g.handleMove({ touches: [tp(1, 100 + TAP_MAX_PX + 1, 100)], changedTouches: [tp(1, 100 + TAP_MAX_PX + 1, 100)] });
  assert.ok(trace(moves).includes('cancel:long-press'));
  const end = g.handleEnd({ changedTouches: [tp(1, 100 + TAP_MAX_PX + 1, 100)] });
  assert.deepEqual(trace(end), []); // drag ended — no click scheduled
});

test('moving beyond the threshold cancels the long-press timer and disarms it', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);
  g.handleStart({ touches: [tp(1, 50, 50)], changedTouches: [tp(1, 50, 50)] });
  assert.equal(g.longPressArmed, true);

  const moves = g.handleMove({
    touches: [tp(1, 50 + TAP_MAX_PX + 1, 50)],
    changedTouches: [tp(1, 50 + TAP_MAX_PX + 1, 50)],
  });
  assert.ok(trace(moves).includes('cancel:long-press'));
  assert.equal(g.longPressArmed, false);

  // Even if the timer fires anyway (race), long-press must not arm.
  g.timerFired('long-press');
  assert.equal(g.isLongPress, false);
});

test('long press arms after the threshold and right-clicks on release', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);
  g.handleStart({ touches: [tp(1, 200, 200)], changedTouches: [tp(1, 200, 200)] });
  clock.tick(LONG_PRESS_MS);
  g.timerFired('long-press');
  assert.equal(g.isLongPress, true);

  const end = g.handleEnd({ changedTouches: [tp(1, 200, 200)] });
  assert.deepEqual(trace(end), [`input:${JSON.stringify({ type: 'click', btn: BTN_RIGHT })}`]);
});

test('finger movement produces relative cursor moves and updates totalMovement', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);
  g.handleStart({ touches: [tp(1, 10, 20)], changedTouches: [tp(1, 10, 20)] });

  const m1 = g.handleMove({ touches: [tp(1, 13, 24)], changedTouches: [tp(1, 13, 24)] });
  assert.deepEqual(trace(m1), ['move:3,4']);
  assert.equal(g.totalMovement, Math.hypot(3, 4));

  const m2 = g.handleMove({ touches: [tp(1, 13, 24)], changedTouches: [tp(1, 13, 24)] });
  assert.deepEqual(trace(m2), []); // zero delta → no action
});

test('drag ends silently — no click, no tap recorded', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);
  g.handleStart({ touches: [tp(1, 0, 0)], changedTouches: [tp(1, 0, 0)] });
  // Movement beyond the threshold disarms long-press during the move itself.
  g.handleMove({ touches: [tp(1, 100, 0)], changedTouches: [tp(1, 100, 0)] });
  assert.equal(g.longPressArmed, false);
  const end = g.handleEnd({ changedTouches: [tp(1, 100, 0)] });
  assert.deepEqual(trace(end), []); // nothing to cancel, no click
  assert.equal(g.lastTapTime, 0);
});

// ── double-tap drag-lock (left button) ─────────────────────────────────────────

test('second tap within window and distance enters left drag-lock instead of clicking', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);

  // First tap → deferred click scheduled.
  g.handleStart({ touches: [tp(1, 100, 100)], changedTouches: [tp(1, 100, 100)] });
  clock.tick(TAP_MAX_MS - 1);
  g.handleEnd({ changedTouches: [tp(1, 100, 100)] });

  // Second tap starts shortly after, nearby → drag-lock.
  clock.tick(DOUBLE_TAP_MAX_MS - DOUBLE_TAP_MAX_MS + 50); // 50ms later
  const start2 = g.handleStart({ touches: [tp(2, 110, 105)], changedTouches: [tp(2, 110, 105)] });
  assert.deepEqual(trace(start2), [
    'cancel:click',
    `input:${JSON.stringify({ type: 'pointer_button', btn: BTN_LEFT, state: 1 })}`,
  ]);
  assert.equal(g.isDragLock, true);
  assert.equal(g.lastTapTime, 0); // gesture consumed

  // Lift quickly with no movement → completes as a double-click (press+release, then click).
  clock.tick(TAP_MAX_MS - 1);
  const end = g.handleEnd({ changedTouches: [tp(2, 110, 105)] });
  assert.deepEqual(trace(end), [
    `input:${JSON.stringify({ type: 'pointer_button', btn: BTN_LEFT, state: 0 })}`,
    `input:${JSON.stringify({ type: 'click', btn: BTN_LEFT })}`,
  ]);
});

test('drag-lock with real movement releases the button without a second click', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);
  g.handleStart({ touches: [tp(1, 100, 100)], changedTouches: [tp(1, 100, 100)] });
  clock.tick(TAP_MAX_MS - 1);
  g.handleEnd({ changedTouches: [tp(1, 100, 100)] });
  clock.tick(50);
  g.handleStart({ touches: [tp(2, 100, 100)], changedTouches: [tp(2, 100, 100)] }); // drag-lock

  g.handleMove({ touches: [tp(2, 300, 100)], changedTouches: [tp(2, 300, 100)] });
  clock.tick(TAP_MAX_MS + 1); // lift slowly after a real drag
  const end = g.handleEnd({ changedTouches: [tp(2, 300, 100)] });
  assert.deepEqual(trace(end), [
    `input:${JSON.stringify({ type: 'pointer_button', btn: BTN_LEFT, state: 0 })}`,
  ]);
});

test('tap outside the double-tap distance window does not drag-lock', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);
  g.handleStart({ touches: [tp(1, 0, 0)], changedTouches: [tp(1, 0, 0)] });
  clock.tick(TAP_MAX_MS - 1);
  g.handleEnd({ changedTouches: [tp(1, 0, 0)] });

  clock.tick(50); // still within the time window…
  const start2 = g.handleStart({
    touches: [tp(2, DOUBLE_TAP_MAX_PX + 1, 0)],
    changedTouches: [tp(2, DOUBLE_TAP_MAX_PX + 1, 0)],
  });
  assert.ok(!trace(start2).some(s => s.includes('pointer_button'))); // no drag-lock
  assert.ok(trace(start2).includes('schedule:long-press:500'));     // normal tap instead
});

test('tap outside the double-tap time window does not drag-lock', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);
  g.handleStart({ touches: [tp(1, 0, 0)], changedTouches: [tp(1, 0, 0)] });
  clock.tick(TAP_MAX_MS - 1);
  g.handleEnd({ changedTouches: [tp(1, 0, 0)] });

  clock.tick(DOUBLE_TAP_MAX_MS + 1); // too late
  const start2 = g.handleStart({ touches: [tp(2, 5, 5)], changedTouches: [tp(2, 5, 5)] });
  assert.ok(!trace(start2).some(s => s.includes('pointer_button')));
});

// ── two-finger gestures ────────────────────────────────────────────────────────

const twoFingers = (ax, ay, bx, by) => [tp(1, ax, ay), tp(2, bx, by)];

test('two-finger drag scrolls with negated deltas (natural scrolling)', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);
  g.handleStart({ touches: twoFingers(100, 100, 200, 100), changedTouches: twoFingers(100, 100, 200, 100) });

  // Fingers move down 40px → content scrolls up (negated y).
  const moves = g.handleMove({
    touches: twoFingers(100, 140, 200, 140),
    changedTouches: twoFingers(100, 140, 200, 140),
  });
  assert.deepEqual(trace(moves), [
    `input:${JSON.stringify({ type: 'pointer_axis', x: 0, y: -40, source: 'continuous', v120_x: 0, v120_y: 0 })}`,
  ]);
});

test('two-finger quick tap defers a right click; second two-finger tap drag-locks instead', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);

  // First two-finger tap.
  g.handleStart({ touches: twoFingers(100, 100, 200, 100), changedTouches: twoFingers(100, 100, 200, 100) });
  clock.tick(TAP_MAX_MS - 1);
  let end = g.handleEnd({ changedTouches: [tp(1, 100, 100), tp(2, 200, 100)] });
  assert.deepEqual(trace(end), [
    `input:${JSON.stringify({ type: 'pointer_axis', x: 0, y: 0, source: 'continuous', v120_x: 0, v120_y: 0 })}`,
    'schedule:right-click:300',
  ]);

  // Second two-finger tap starts nearby, within window → right drag-lock, cancels pending click.
  clock.tick(50);
  const start2 = g.handleStart({ touches: twoFingers(105, 100, 205, 100), changedTouches: twoFingers(105, 100, 205, 100) });
  // Standard transition cancels first, then the drag-lock press.
  assert.deepEqual(trace(start2), [
    'cancel:long-press', 'cancel:click', 'cancel:right-click',
    `input:${JSON.stringify({ type: 'pointer_button', btn: BTN_RIGHT, state: 1 })}`,
  ]);
  assert.equal(g.isRightDragLock, true);

  // During right drag-lock, movement moves the cursor instead of scrolling.
  const moves = g.handleMove({
    touches: twoFingers(105, 130, 205, 130),
    changedTouches: twoFingers(105, 130, 205, 130),
  });
  assert.deepEqual(trace(moves), ['move:0,30']);

  // Lift → release right button.
  end = g.handleEnd({ changedTouches: [tp(1, 105, 130), tp(2, 205, 130)] });
  assert.deepEqual(trace(end), [
    `input:${JSON.stringify({ type: 'pointer_button', btn: BTN_RIGHT, state: 0 })}`,
  ]);
});

test('two-finger drag that moves too much is not a tap', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);
  g.handleStart({ touches: twoFingers(100, 100, 200, 100), changedTouches: twoFingers(100, 100, 200, 100) });
  clock.tick(TAP_MAX_MS - 1);
  g.handleMove({
    touches: twoFingers(100 + TAP_MAX_PX + 5, 100, 200 + TAP_MAX_PX + 5, 100),
    changedTouches: twoFingers(100 + TAP_MAX_PX + 5, 100, 200 + TAP_MAX_PX + 5, 100),
  });
  const end = g.handleEnd({ changedTouches: [tp(1, 116, 100), tp(2, 216, 100)] });
  // Scroll stop only; no right-click scheduled, no tap recorded.
  assert.deepEqual(trace(end), [
    `input:${JSON.stringify({ type: 'pointer_axis', x: 0, y: 0, source: 'continuous', v120_x: 0, v120_y: 0 })}`,
  ]);
  assert.equal(g.lastTwoTapTime, 0);
});

test('two-finger start cancels an in-progress single-touch gesture', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);
  g.handleStart({ touches: [tp(1, 50, 50)], changedTouches: [tp(1, 50, 50)] });
  assert.equal(g.touchId, 1);

  // Second finger lands → single-touch gesture abandoned.
  const actions = g.handleStart({ touches: twoFingers(50, 50, 150, 50), changedTouches: [tp(2, 150, 50)] });
  assert.ok(trace(actions).includes('cancel:long-press'));
  assert.equal(g.touchId, null);
});

// ── cancel / reset ─────────────────────────────────────────────────────────────

test('cancel releases held drag-lock buttons and clears all state', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);
  // Enter left drag-lock.
  g.handleStart({ touches: [tp(1, 0, 0)], changedTouches: [tp(1, 0, 0)] });
  clock.tick(TAP_MAX_MS - 1);
  g.handleEnd({ changedTouches: [tp(1, 0, 0)] });
  clock.tick(50);
  g.handleStart({ touches: [tp(2, 5, 5)], changedTouches: [tp(2, 5, 5)] });
  assert.equal(g.isDragLock, true);

  const actions = g.handleCancel();
  assert.deepEqual(trace(actions), [
    'cancel:long-press', 'cancel:click', 'cancel:right-click',
    `input:${JSON.stringify({ type: 'pointer_button', btn: BTN_LEFT, state: 0 })}`,
  ]);
  assert.equal(g.isDragLock, false);
  assert.equal(g.touchId, null);
  assert.equal(g.lastTapTime, 0);

  g.reset();
  assert.equal(g.isRightDragLock, false);
});

test('timerFired click/right-click are pure outputs — the caller consumes the tap window', () => {
  const clock = makeClock();
  const g = new TouchGestureState(clock.now);
  // Schedule a deferred click via a quick tap…
  g.handleStart({ touches: [tp(1, 0, 0)], changedTouches: [tp(1, 0, 0)] });
  clock.tick(TAP_MAX_MS - 1);
  g.handleEnd({ changedTouches: [tp(1, 0, 0)] });
  // …then let it expire (caller clears lastTapTime when the timer fires).
  g.timerFired('click');
  assert.equal(g.lastTapTime, clock.now()); // machine does not clear it itself
});
