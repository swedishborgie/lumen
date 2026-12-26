/**
 * DOM fixture helper for browser-client unit tests.
 *
 * Wraps happy-dom's Window so tests get a real (if headless) document without
 * touching the shipped `web/` code: modules under test keep using plain
 * `document.*` / `window.*` references, and this helper swaps the globals in
 * for the duration of one test, then restores whatever was there before.
 *
 * Usage:
 *   import { withDom } from './fixtures/dom.mjs';
 *
 *   test('something', () => {
 *     const { document, window } = withDom(t);
 *     ...
 *   });
 *
 * Each call to withDom creates a fresh Window (and thus a fresh localStorage,
 * event registry, and element tree) so tests never leak state into each other.
 */

import { Window } from 'happy-dom';

/**
 * Browser globals that happy-dom provides but Node also defines (or that are
 * simply expected to exist). Saved before swap, restored afterwards.
 *
 * NOTE: `fetch` is deliberately NOT installed — happy-dom's fetch would shadow
 * Node's and break tests that stub it (see client-signaling.test.mjs).
 * `navigator` is getter-only on modern Node globalThis, so it is swapped with
 * defineProperty instead of plain assignment.
 *
 * Canvas: happy-dom has no 2d context implementation, so
 * HTMLCanvasElement.prototype.getContext('2d') returns null. Tests that need a
 * canvas install `installRecordingContext(window)` themselves; this fixture
 * also exposes happy-dom's ImageBitmap/ImageData constructors (Node lacks
 * ImageBitmap) but never patches getContext globally.
 */
const GLOBAL_NAMES = [
  'window', 'document', 'location', 'history',
  'HTMLElement', 'HTMLInputElement', 'HTMLTextAreaElement', 'HTMLButtonElement',
  'Event', 'CustomEvent', 'KeyboardEvent', 'PointerEvent', 'MouseEvent', 'TouchEvent',
  'WheelEvent', 'FocusEvent', 'InputEvent',
  'localStorage', 'sessionStorage', 'requestAnimationFrame', 'cancelAnimationFrame',
  'getComputedStyle', 'matchMedia', 'navigator', 'devicePixelRatio',
  'ImageData', 'ImageBitmap', 'createImageBitmap',
];

/**
 * Install a fresh happy-dom Window as the process globals.
 *
 * @param {object} t  The test context (`node:test`); cleanup is registered via `t.after`.
 * @returns {{ window: Window, document: Document }} The live handles for assertions.
 */
export function withDom(t) {
  const win = new Window({ url: 'http://localhost/' });

  const saved = {};
  for (const name of GLOBAL_NAMES) saved[name] = globalThis[name];

  // happy-dom exposes its window properties directly on the Window instance;
  // copy the ones we promised so `globalThis.document === win.document` holds.
  Object.assign(globalThis, {
    window: win,
    document: win.document,
    location: win.location,
    history: win.history,
    HTMLElement: win.HTMLElement,
    HTMLInputElement: win.HTMLInputElement,
    HTMLTextAreaElement: win.HTMLTextAreaElement,
    HTMLButtonElement: win.HTMLButtonElement,
    Event: win.Event,
    CustomEvent: win.CustomEvent,
    KeyboardEvent: win.KeyboardEvent,
    PointerEvent: win.PointerEvent,
    MouseEvent: win.MouseEvent,
    TouchEvent: win.TouchEvent,
    WheelEvent: win.WheelEvent,
    FocusEvent: win.FocusEvent,
    InputEvent: win.InputEvent,
    localStorage: win.localStorage,
    sessionStorage: win.sessionStorage,
    requestAnimationFrame: win.requestAnimationFrame.bind(win),
    cancelAnimationFrame: win.cancelAnimationFrame.bind(win),
    getComputedStyle: win.getComputedStyle.bind(win),
    matchMedia: win.matchMedia.bind(win),
    devicePixelRatio: win.devicePixelRatio,
    ImageData: win.ImageData,
    ImageBitmap: win.ImageBitmap,
    createImageBitmap: (...args) => win.createImageBitmap(...args),
  });

  // `navigator` is a getter-only property on Node's globalThis; redefine it.
  Object.defineProperty(globalThis, 'navigator', {
    value: win.navigator,
    configurable: true,
    writable: true,
  });

  t.after(() => {
    Object.assign(globalThis, saved);
    // happy-dom keeps timers/sockets alive until closed; do it so node:test can exit.
    void win.happyDOM?.close?.();
  });

  return { window: win, document: win.document };
}

/**
 * Install a recording 2d-context stub on happy-dom's HTMLCanvasElement.
 *
 * happy-dom ships no canvas backend, so `getContext('2d')` returns null. For
 * behavior-level tests (what gets drawn, where, in what order) this stub is
 * enough — it records every call and can hand out fake ImageBitmaps from
 * `createImageBitmap`. It deliberately does NOT render pixels; pixel-truth
 * assertions belong to a real-browser e2e suite.
 *
 * @param {Window} win  The happy-dom window from withDom().
 * @returns {{ calls: object[] }} Shared call log (reset between tests as needed).
 */
export function installRecordingContext(win) {
  const state = { calls: [] };

  const recordingCtx = () => {
    const ctx = { canvas: null };
    // Record everything the code under test might call; no-op by default.
    const methods = [
      'scale', 'clearRect', 'drawImage', 'save', 'restore', 'translate',
      'beginPath', 'closePath', 'moveTo', 'lineTo', 'stroke', 'fill',
      'fillRect', 'setTransform', 'rotate', 'fillText', 'strokeText',
      'measureText', 'arc', 'rect', 'clip',
    ];
    for (const name of methods) {
      ctx[name] = (...args) => { state.calls.push({ method: name, args }); };
    }
    return ctx;
  };

  win.HTMLCanvasElement.prototype.getContext = function getContext(type) {
    if (type !== '2d') return null;
    if (!this.__ctx2d) {
      this.__ctx2d = recordingCtx();
      this.__ctx2d.canvas = this;
    }
    return this.__ctx2d;
  };

  // happy-dom's createImageBitmap rejects Node-realm ImageData instances
  // (cross-realm instanceof check), and web/ui/cursor.mjs constructs them with
  // the global ImageData. Replace it with one that records without type checks.
  win.createImageBitmap = async function createImageBitmap(source) {
    state.calls.push({ method: 'createImageBitmap', args: [source] });
    return { width: source?.width ?? 0, height: source?.height ?? 0, __bitmap: true };
  };

  return state;
}