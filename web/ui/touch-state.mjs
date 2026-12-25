/**
 * touch-state.mjs — Pure gesture-recognition state machine for Lumen's
 * trackpad-style touch input.
 *
 * Extracted from touch.mjs so the gesture logic (tap vs long-press vs
 * double-tap drag-lock, two-finger scroll vs two-finger tap/right-drag) can
 * be unit-tested without a DOM, timers, or a compositor connection.
 *
 * The state machine is *synchronous and deterministic*: every event handler
 * returns the actions the caller must perform (send input messages, schedule
 * or cancel timers). Scheduling is the caller's job — this module never calls
 * setTimeout itself — which keeps time under test control.
 *
 * Actions returned by handlers:
 *   { type: 'input', obj }                  → client.sendInput(obj)
 *   { type: 'schedule', kind, ms }         → set a timer; kind is one of
 *                                            'long-press' | 'click' | 'right-click'
 *   { type: 'cancel', kind }               → clear the timer of that kind
 *
 * Timer callbacks are reported back via `timerFired(kind)`; the caller passes
 * them in as they fire.
 */

// Linux evdev button codes (BTN_*), matching lumen-client.mjs's BTN_CODES.
export const BTN_LEFT  = 272;
export const BTN_RIGHT = 273;

/** Maximum milliseconds for a touch to be considered a tap. */
export const TAP_MAX_MS  = 200;
/** Maximum total pixel movement (CSS px) for a touch to be considered a tap. */
export const TAP_MAX_PX  = 10;
/** Hold duration in milliseconds before a stationary press becomes a right-click. */
export const LONG_PRESS_MS = 500;
/** Maximum milliseconds between a tap and the start of the second touch to enter drag-lock. */
export const DOUBLE_TAP_MAX_MS = 300;
/** Maximum CSS pixel distance between a tap and the second touch to enter drag-lock. */
export const DOUBLE_TAP_MAX_PX = 30;

/** A minimal touch point: identifier + client coordinates (CSS pixels). */
// @typedef {{ identifier: number, clientX: number, clientY: number }} TouchPoint

/**
 * Trackpad-style gesture recognition for one container.
 *
 * Mirrors the original TouchHandler semantics exactly:
 *   - single-finger drag             → relative cursor movement (1:1 delta)
 *   - quick tap                      → left click (deferred by DOUBLE_TAP_MAX_MS)
 *   - long press (LONG_PRESS_MS)     → right click on finger lift
 *   - two-finger drag                → scroll wheel events (negated = natural)
 *   - double-tap then drag           → hold left button until lift (drag-lock)
 *   - two-finger tap then two-finger drag → hold right button (right drag-lock)
 */
export class TouchGestureState {
  constructor(now = () => Date.now()) {
    this.#now = now;

    // ── Single-touch gesture state ────────────────────────────────────────────
    this.touchId       = null;  // identifier of the tracked single touch
    this.startX        = 0;     // clientX at touchstart
    this.startY        = 0;     // clientY at touchstart
    this.lastX         = 0;     // clientX at previous touchmove
    this.lastY         = 0;     // clientY at previous touchmove
    this.startTime     = 0;     // now() at touchstart
    this.totalMovement = 0;     // distance from start, CSS px
    this.isLongPress   = false; // true once the long-press threshold armed

    // ── Double-tap drag state (left button) ───────────────────────────────────
    this.lastTapTime   = 0;     // now() when the last quick tap fired (0 = none)
    this.lastTapX      = 0;
    this.lastTapY      = 0;
    this.isDragLock    = false; // left button held for a double-tap drag

    // ── Two-finger scroll / right-drag state ──────────────────────────────────
    this.scrollTouches       = new Map(); // identifier → { x, y }
    this.lastScrollMidX      = 0;
    this.lastScrollMidY      = 0;
    this.twoFingerStartTime  = 0;
    this.twoFingerStartMidX  = 0;
    this.twoFingerStartMidY  = 0;
    this.lastTwoTapTime      = 0;   // now() of last recognized two-finger tap
    this.lastTwoTapMidX      = 0;
    this.lastTwoTapMidY      = 0;
    this.isRightDragLock     = false;

    /** Whether the long-press timer is currently armed (caller schedules it). */
    this.longPressArmed = false;
  }

  #now;

  // ── event entry points ───────────────────────────────────────────────────────

  /**
   * Handle a touchstart. `touches` is the full list of active touches and
   * `changedTouches` the ones that changed, both as TouchPoint arrays.
   * @returns {object[]} actions to perform
   */
  handleStart({ touches, changedTouches }) {
    // ── two-finger scroll / right-drag entry ─────────────────────────────────
    if (touches.length === 2) {
      const actions = [];
      // Transition: cancel any in-progress single-touch gesture.
      actions.push({ type: 'cancel', kind: 'long-press' });
      actions.push({ type: 'cancel', kind: 'click' });
      this.touchId = null;
      this.longPressArmed = false;
      // Clear tap state so a preceding tap doesn't accidentally trigger drag-lock.
      this.lastTapTime = 0;

      // Record both touch positions for scroll / right-drag delta computation.
      this.scrollTouches.clear();
      for (const t of touches) {
        this.scrollTouches.set(t.identifier, { x: t.clientX, y: t.clientY });
      }
      const [a, b] = [...this.scrollTouches.values()];
      this.lastScrollMidX = (a.x + b.x) / 2;
      this.lastScrollMidY = (a.y + b.y) / 2;

      // Record start time and midpoint for two-finger tap detection.
      this.twoFingerStartTime = this.#now();
      this.twoFingerStartMidX = this.lastScrollMidX;
      this.twoFingerStartMidY = this.lastScrollMidY;

      // ── Two-finger double-tap drag detection ──────────────────────────────
      // If this two-finger touch starts within the double-tap window of the last
      // recognized two-finger tap, enter right-button drag-lock.
      const timeSinceLastTwoTap = this.#now() - this.lastTwoTapTime;
      const distFromLastTwoTap  = Math.hypot(
        this.lastScrollMidX - this.lastTwoTapMidX,
        this.lastScrollMidY - this.lastTwoTapMidY,
      );
      if (this.lastTwoTapTime > 0
          && timeSinceLastTwoTap < DOUBLE_TAP_MAX_MS
          && distFromLastTwoTap  < DOUBLE_TAP_MAX_PX) {
        // Cancel the deferred right click — we're entering drag-lock instead.
        actions.push({ type: 'cancel', kind: 'right-click' });
        this.isRightDragLock = true;
        this.lastTwoTapTime  = 0; // consume the gesture
        actions.push({ type: 'input', obj: { type: 'pointer_button', btn: BTN_RIGHT, state: 1 } });
      }

      return actions;
    }

    // ── single-touch start ────────────────────────────────────────────────────
    if (touches.length === 1 && this.touchId === null) {
      let actions = [];
      const t = changedTouches[0];
      this.touchId       = t.identifier;
      this.startX        = t.clientX;
      this.startY        = t.clientY;
      this.lastX         = t.clientX;
      this.lastY         = t.clientY;
      this.startTime     = this.#now();
      this.totalMovement = 0;
      this.isLongPress   = false;

      // ── Double-tap drag detection ─────────────────────────────────────────
      // If this touch starts within the double-tap window (time + distance) of
      // the last recognized tap, enter drag-lock: hold the left button down.
      const timeSinceLastTap = this.#now() - this.lastTapTime;
      const distFromLastTap  = Math.hypot(t.clientX - this.lastTapX, t.clientY - this.lastTapY);
      if (this.lastTapTime > 0
          && timeSinceLastTap < DOUBLE_TAP_MAX_MS
          && distFromLastTap < DOUBLE_TAP_MAX_PX) {
        // Cancel the deferred click — we're entering drag-lock instead.
        actions = [{ type: 'cancel', kind: 'click' }];
        this.isDragLock  = true;
        this.lastTapTime = 0;  // consume the gesture
        actions.push({ type: 'input', obj: { type: 'pointer_button', btn: BTN_LEFT, state: 1 } });
        // Don't start the long-press timer during drag-lock.
        return actions;
      }

      // Start long-press timer.
      this.longPressArmed = true;
      return [{ type: 'schedule', kind: 'long-press', ms: LONG_PRESS_MS }];
    }

    return [];
  }

  /**
   * Handle a touchmove. `touches` is the full active list, `changedTouches`
   * the changed ones.
   * @returns {object[]} actions; cursor movement surfaces as `{ type: 'move',
   *   dx, dy }` actions — the caller applies display scaling and clamping
   *   before sending pointer_motion.
   */
  handleMove({ touches, changedTouches }) {
    // ── two-finger scroll / right-drag movement ──────────────────────────────
    if (this.scrollTouches.size === 2 && touches.length >= 2) {
      const actions = [];
      // Update positions for any changed touches.
      for (const t of changedTouches) {
        if (this.scrollTouches.has(t.identifier)) {
          this.scrollTouches.set(t.identifier, { x: t.clientX, y: t.clientY });
        }
      }
      const [a, b] = [...this.scrollTouches.values()];
      const midX = (a.x + b.x) / 2;
      const midY = (a.y + b.y) / 2;
      const dx   = midX - this.lastScrollMidX;
      const dy   = midY - this.lastScrollMidY;
      if (dx !== 0 || dy !== 0) {
        if (this.isRightDragLock) {
          // Right drag-lock: move cursor with midpoint instead of scrolling.
          actions.push({ type: 'move', dx, dy });
        } else {
          // Negate: dragging fingers downward scrolls content upward (natural scroll).
          actions.push({ type: 'input', obj: {
            type: 'pointer_axis', x: -dx, y: -dy, source: 'continuous', v120_x: 0, v120_y: 0,
          } });
        }
      }
      this.lastScrollMidX = midX;
      this.lastScrollMidY = midY;
      return actions;
    }

    // ── single-touch trackpad movement ────────────────────────────────────────
    if (this.touchId === null) return [];
    const tracked = changedTouches.find(t => t.identifier === this.touchId);
    if (!tracked) return [];

    const dx = tracked.clientX - this.lastX;
    const dy = tracked.clientY - this.lastY;
    this.lastX = tracked.clientX;
    this.lastY = tracked.clientY;

    const dist = Math.hypot(tracked.clientX - this.startX, tracked.clientY - this.startY);
    this.totalMovement = dist;

    const actions = [];
    // If the finger has moved beyond the tap threshold, cancel the long-press timer.
    if (dist >= TAP_MAX_PX) {
      if (this.longPressArmed) {
        actions.push({ type: 'cancel', kind: 'long-press' });
      }
      this.longPressArmed = false;
      this.isLongPress = false;
    }

    if (dx !== 0 || dy !== 0) {
      actions.push({ type: 'move', dx, dy });
    }
    return actions;
  }

  /**
   * Handle a touchend. Returns actions; `click`/`right-click` schedules are
   * deferred so a following drag-lock can cancel them (double-tap detection).
   * @returns {object[]}
   */
  handleEnd({ changedTouches }) {
    // ── two-finger scroll / right-drag end ───────────────────────────────────
    if (this.scrollTouches.size === 2) {
      const actions = [];
      for (const t of changedTouches) {
        this.scrollTouches.delete(t.identifier);
      }
      // Act when the last finger of the pair lifts.
      if (this.scrollTouches.size < 2) {
        if (this.isRightDragLock) {
          // Right drag-lock ends: release right button.
          this.isRightDragLock = false;
          actions.push({ type: 'input', obj: { type: 'pointer_button', btn: BTN_RIGHT, state: 0 } });
        } else {
          // Send a scroll stop frame.
          actions.push({ type: 'input', obj: {
            type: 'pointer_axis', x: 0, y: 0, source: 'continuous', v120_x: 0, v120_y: 0,
          } });

          // Detect a two-finger tap for potential right-button double-tap drag.
          const twoFingerElapsed = this.#now() - this.twoFingerStartTime;
          const twoFingerMovement = Math.hypot(
            this.lastScrollMidX - this.twoFingerStartMidX,
            this.lastScrollMidY - this.twoFingerStartMidY,
          );
          if (twoFingerElapsed < TAP_MAX_MS && twoFingerMovement < TAP_MAX_PX) {
            this.lastTwoTapTime = this.#now();
            this.lastTwoTapMidX = this.lastScrollMidX;
            this.lastTwoTapMidY = this.lastScrollMidY;
            // Defer right click to allow a second two-finger tap to cancel it and
            // enter right-button drag-lock instead.
            actions.push({ type: 'schedule', kind: 'right-click', ms: DOUBLE_TAP_MAX_MS });
          } else {
            this.lastTwoTapTime = 0;
          }
        }
        this.scrollTouches.clear();
      }
      return actions;
    }

    // ── single-touch end ──────────────────────────────────────────────────────
    const tracked = changedTouches.find(t => t.identifier === this.touchId);
    if (!tracked) return [];

    const actions = [];
    if (this.longPressArmed) {
      actions.push({ type: 'cancel', kind: 'long-press' });
      this.longPressArmed = false;
    }
    const wasLongPress = this.isLongPress;
    this.touchId     = null;
    this.isLongPress = false;

    // ── Drag-lock end ─────────────────────────────────────────────────────────
    if (this.isDragLock) {
      this.isDragLock = false;
      const elapsed = this.#now() - this.startTime;
      actions.push({ type: 'input', obj: { type: 'pointer_button', btn: BTN_LEFT, state: 0 } });
      // If the second touch was a quick tap with minimal movement, the user intended
      // a double-click (not a drag). The drag-lock press+release counts as click 1;
      // send a second click to complete the double-click sequence.
      if (elapsed < TAP_MAX_MS && this.totalMovement < TAP_MAX_PX) {
        actions.push({ type: 'input', obj: { type: 'click', btn: BTN_LEFT } });
      }
      return actions;
    }

    const elapsed = this.#now() - this.startTime;

    if (wasLongPress) {
      // Long-press: right click on release.
      actions.push({ type: 'input', obj: { type: 'click', btn: BTN_RIGHT } });
    } else if (elapsed < TAP_MAX_MS && this.totalMovement < TAP_MAX_PX) {
      // Quick tap: record position for potential double-tap drag, then defer the
      // left click by DOUBLE_TAP_MAX_MS so we can cancel it if drag-lock follows.
      this.lastTapTime = this.#now();
      this.lastTapX    = tracked.clientX;
      this.lastTapY    = tracked.clientY;
      actions.push({ type: 'schedule', kind: 'click', ms: DOUBLE_TAP_MAX_MS });
    }
    // Otherwise: drag ended — cursor already moved, no click needed.
    return actions;
  }

  /** Handle a touchcancel: drop all in-flight gesture state. */
  handleCancel() {
    const actions = [
      { type: 'cancel', kind: 'long-press' },
      { type: 'cancel', kind: 'click' },
      { type: 'cancel', kind: 'right-click' },
    ];
    if (this.isDragLock) {
      this.isDragLock = false;
      actions.push({ type: 'input', obj: { type: 'pointer_button', btn: BTN_LEFT, state: 0 } });
    }
    if (this.isRightDragLock) {
      this.isRightDragLock = false;
      actions.push({ type: 'input', obj: { type: 'pointer_button', btn: BTN_RIGHT, state: 0 } });
    }
    this.touchId        = null;
    this.longPressArmed = false;
    this.isLongPress    = false;
    this.lastTapTime    = 0;
    this.lastTwoTapTime = 0;
    this.scrollTouches.clear();
    return actions;
  }

  /**
   * Report that a previously scheduled timer fired. Only 'long-press' changes
   * state here — the deferred click timers are pure output (the caller just
   * sends the click) and their only side effect, consuming the tap window,
   * happens when the callback runs in the caller.
   * @param {'long-press'|'click'|'right-click'} kind
   */
  timerFired(kind) {
    if (kind === 'long-press') {
      this.longPressArmed = false;
      // Only arm long-press if the finger hasn't moved too much. The caller
      // guarantees totalMovement < TAP_MAX_PX at fire time by cancelling on move.
      if (this.totalMovement < TAP_MAX_PX) {
        this.isLongPress = true;
      }
    }
  }

  /** Full reset, e.g. on unbind. */
  reset() {
    this.handleCancel();
    this.startX = this.startY = this.lastX = this.lastY = 0;
    this.startTime = 0;
    this.totalMovement = 0;
    this.lastTapX = this.lastTapY = 0;
    this.twoFingerStartTime = 0;
    this.twoFingerStartMidX = this.twoFingerStartMidY = 0;
    this.lastTwoTapMidX = this.lastTwoTapMidY = 0;
  }
}
