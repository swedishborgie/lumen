/**
 * touch.mjs — TouchHandler for Lumen.
 *
 * Implements trackpad-style touch input for mobile browsers:
 *   - Single-finger drag             → relative cursor movement (1:1 delta mapping)
 *   - Quick tap                      → left click (deferred by DOUBLE_TAP_MAX_MS)
 *   - Long press (500 ms)            → right click on finger lift
 *   - Two-finger drag                → scroll wheel events
 *   - Double-tap drag                → hold left button while dragging (tap, then tap-and-hold
 *                                      within DOUBLE_TAP_MAX_MS to enter drag-lock; lift to release)
 *   - Two-finger double-tap drag     → hold right button while dragging (two-finger tap, then
 *                                      two-finger tap-and-hold within DOUBLE_TAP_MAX_MS; lift to release)
 *
 * Touch events call preventDefault() so they do not also fire as Pointer
 * Events, avoiding double-handling by InputHandler.
 *
 * All gesture recognition lives in the pure state machine (touch-state.mjs);
 * this class is the DOM/timer/client adapter: it forwards touch events to the
 * machine, executes the returned actions (sendInput / scheduling timers), and
 * applies display scaling + clamping to cursor moves.
 */

import { getDisplayScale } from './coords.mjs';
import { TouchGestureState } from './touch-state.mjs';

export class TouchHandler {
  #videoEl;
  #container;
  #client;
  #getMousePos;   // () => { x, y }  — reads current compositor cursor coords
  #setMousePos;   // (x, y) => void  — writes updated compositor cursor coords

  /** Pure gesture-recognition state machine. */
  #gesture = new TouchGestureState();

  /** Timers handed out by the machine's 'schedule' actions, keyed by kind. */
  #timers = { longPress: null, click: null, rightClick: null };

  #handlers = {};

  /**
   * @param {HTMLElement} container           The video container element.
   * @param {HTMLVideoElement} videoEl        The video element (used for coordinate scaling).
   * @param {import('../lumen-client.mjs').LumenClient} client
   * @param {() => { x: number, y: number }} getMousePos   Returns current compositor cursor position.
   * @param {(x: number, y: number) => void} setMousePos   Updates compositor cursor position.
   */
  constructor(container, videoEl, client, getMousePos, setMousePos) {
    this.#container   = container;
    this.#videoEl     = videoEl;
    this.#client      = client;
    this.#getMousePos = getMousePos;
    this.#setMousePos = setMousePos;
  }

  /** Attach touch event listeners. */
  bind() {
    const onStart  = (e) => this.#handleTouchStart(e);
    const onMove   = (e) => this.#handleTouchMove(e);
    const onEnd    = (e) => this.#handleTouchEnd(e);
    const onCancel = (e) => this.#handleTouchCancel(e);

    // passive:false required so preventDefault() can suppress pointer events
    // and native browser scroll/zoom.
    this.#container.addEventListener('touchstart',  onStart,  { passive: false });
    this.#container.addEventListener('touchmove',   onMove,   { passive: false });
    this.#container.addEventListener('touchend',    onEnd,    { passive: false });
    this.#container.addEventListener('touchcancel', onCancel, { passive: false });

    this.#handlers = { onStart, onMove, onEnd, onCancel };
  }

  /**
   * Retarget the coordinate-scaling reference element after the <video> was
   * replaced in the DOM (e.g. by the WS-fallback canvas). Touch listeners
   * live on the container and are unaffected; only the scale source follows.
   *
   * @param {HTMLElement} newEl  Replacement media element (canvas or video).
   */
  retargetMediaElement(newEl) {
    this.#videoEl = newEl;
  }

  /** Detach touch event listeners. */
  unbind() {
    const { onStart, onMove, onEnd, onCancel } = this.#handlers;
    if (!onStart) return;
    this.#container.removeEventListener('touchstart',  onStart);
    this.#container.removeEventListener('touchmove',   onMove);
    this.#container.removeEventListener('touchend',    onEnd);
    this.#container.removeEventListener('touchcancel', onCancel);
    this.#handlers = {};
    for (const key of Object.keys(this.#timers)) this.#clearTimer(key);
    this.#gesture.reset();
  }

  // ── private helpers ───────────────────────────────────────────────────────────

  #clearTimer(key) {
    if (this.#timers[key] !== null) {
      clearTimeout(this.#timers[key]);
      this.#timers[key] = null;
    }
  }

  /** Send a mouse button press then immediate release. */
  #click(btn) {
    this.#client.sendInput({ type: 'pointer_button', btn, state: 1 });
    this.#client.sendInput({ type: 'pointer_button', btn, state: 0 });
  }

  /** Apply a compositor-space delta to the tracked cursor position. */
  #moveCursor(dxClient, dyClient) {
    const { scaleX, scaleY, vw, vh } = getDisplayScale(this.#videoEl);
    const pos = this.#getMousePos();
    const nx  = Math.max(0, Math.min(vw - 1, pos.x + dxClient * scaleX));
    const ny  = Math.max(0, Math.min(vh - 1, pos.y + dyClient * scaleY));
    this.#setMousePos(nx, ny);
    this.#client.sendInput({ type: 'pointer_motion', x: nx, y: ny });
  }

  /**
   * Execute the actions returned by the gesture state machine.
   * @param {object[]} actions
   */
  #runActions(actions) {
    for (const action of actions) {
      switch (action.type) {
        case 'input':
          // The machine emits {type:'click', btn} for tap/long-press effects;
          // translate to the pointer_button press+release pair the compositor
          // expects (a bare 'click' type does not exist in InputEvent).
          if (action.obj.type === 'click') {
            this.#click(action.obj.btn);
          } else {
            this.#client.sendInput(action.obj);
          }
          break;
        case 'move':
          this.#moveCursor(action.dx, action.dy);
          break;
        case 'cancel':
          this.#clearTimer(TIMER_KEY[action.kind]);
          break;
        case 'schedule': {
          const key = TIMER_KEY[action.kind];
          this.#clearTimer(key);
          this.#timers[key] = setTimeout(() => {
            this.#timers[key] = null;
            this.#onTimerFired(action.kind);
          }, action.ms);
          break;
        }
      }
    }
  }

  /** A scheduled timer fired — tell the machine, then emit its effect. */
  #onTimerFired(kind) {
    this.#gesture.timerFired(kind);
    if (kind === 'long-press') return; // effect is observed on touchend via isLongPress
    if (kind === 'click') {
      // Tap window expired with no drag-lock following: emit the deferred click.
      this.#gesture.lastTapTime = 0;
      this.#click(272);
    } else if (kind === 'right-click') {
      this.#gesture.lastTwoTapTime = 0;
      this.#click(273);
    }
  }

  // ── event handlers ────────────────────────────────────────────────────────────

  #handleTouchStart(e) {
    e.preventDefault();
    this.#runActions(this.#gesture.handleStart({
      touches:        [...e.touches],
      changedTouches: [...e.changedTouches],
    }));
  }

  #handleTouchMove(e) {
    e.preventDefault();
    this.#runActions(this.#gesture.handleMove({
      touches:        [...e.touches],
      changedTouches: [...e.changedTouches],
    }));
  }

  #handleTouchEnd(e) {
    e.preventDefault();
    this.#runActions(this.#gesture.handleEnd({
      changedTouches: [...e.changedTouches],
    }));
  }

  #handleTouchCancel(e) {
    e.preventDefault();
    this.#runActions(this.#gesture.handleCancel());
  }
}

/** Maps machine timer kinds to the internal timer slot keys. */
const TIMER_KEY = { 'long-press': 'longPress', click: 'click', 'right-click': 'rightClick' };
