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
 */
const GLOBAL_NAMES = [
  'window', 'document', 'location', 'history',
  'HTMLElement', 'HTMLInputElement', 'HTMLTextAreaElement', 'HTMLButtonElement',
  'Event', 'CustomEvent', 'KeyboardEvent', 'PointerEvent', 'MouseEvent', 'TouchEvent',
  'WheelEvent', 'FocusEvent', 'InputEvent',
  'localStorage', 'sessionStorage', 'requestAnimationFrame', 'cancelAnimationFrame',
  'getComputedStyle', 'matchMedia', 'navigator', 'devicePixelRatio',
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