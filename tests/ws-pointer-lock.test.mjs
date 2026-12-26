/**
 * Regression tests for pointer lock / fullscreen retargeting under the WS
 * fallback (web/lumen-ui.mjs #mediaElement()).
 *
 * When the WebSocket fallback activates, LumenUI swaps the <video> element for
 * a <canvas>. Fullscreen and pointer-lock requests must target the LIVE media
 * element — requesting them on the detached <video> silently fails in Chromium
 * (a detached element has no browsing context), which would leave the user
 * unable to enter fullscreen or lock the cursor.
 *
 * These tests drive LumenUI end-to-end through happy-dom: they simulate the
 * statechange → transportchange sequence that swaps the media element, then
 * verify pointer lock is requested on the canvas (not the detached video).
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { withDom, installRecordingContext } from './fixtures/dom.mjs';

const { LumenUI } = await import('../web/lumen-ui.mjs');
const { CursorManager } = await import('../web/ui/cursor.mjs');

/** Minimal client fake: records events + sendRequestSettings payloads. */
class FakeClient {
  constructor() {
    this.#listeners = new Map();
    this.state = 'idle';
    this.usingWsTransport = false;
    this.capabilities = null;
    this.stream = null;
    this.settingsRequests = [];
  }
  #listeners;
  addEventListener(type, fn) {
    if (!this.#listeners.has(type)) this.#listeners.set(type, new Set());
    this.#listeners.get(type).add(fn);
  }
  removeEventListener(type, fn) { this.#listeners.get(type)?.delete(fn); }
  dispatchEvent(event) {
    for (const fn of this.#listeners.get(event.type) ?? []) fn(event);
    return true;
  }
  sendRequestSettings(opts) { this.settingsRequests.push(opts); }
  sendInput() {}
  setVideoRenderer() {}
  sendMetricsSubscription() {}
}

/** Build the DOM elements LumenUI's constructor expects. */
function buildElements(document) {
  const video = document.createElement('video');
  video.videoWidth = 1920;
  video.videoHeight = 1080;
  const videoContainer = document.createElement('div');
  videoContainer.appendChild(video);
  const cursorCanvas = document.createElement('canvas');
  const perfCanvas = document.createElement('canvas');
  const btnConnect = document.createElement('button');
  const btnFullscreen = document.createElement('button');
  const statusEl = document.createElement('div');
  const transportRow = document.createElement('div');
  const transportValue = document.createElement('span');
  const fullscreenHint = document.createElement('div');
  const splash = document.createElement('div');
  const splashStatus = document.createElement('div');
  document.body.append(
    videoContainer, cursorCanvas, perfCanvas, btnConnect, btnFullscreen,
    statusEl, transportRow, transportValue, fullscreenHint, splash, splashStatus,
  );
  return {
    video, videoContainer, cursorCanvas, perfCanvas, btnConnect, btnFullscreen,
    statusEl, transportRow, transportValue, fullscreenHint, splash, splashStatus,
    clipboardInput: document.createElement('textarea'),
    debugToggle: null, debugLevel: null, debugLevelRow: null,
    btnCopyMetrics: null, macModeToggle: null, displayAuto: null, displayFixed: null,
    displayFixedControls: null, displayPreset720p: null, displayPreset1080p: null,
    displayCustomW: null, displayCustomH: null, displayApply: null, uiScaleRow: null,
    uiScaleToggle: null, gamepadList: null, perfToggle: null,
  };
}

/** Record requestPointerLock calls on an element. */
function recordPointerLock(el) {
  el.__lockCalls = [];
  el.requestPointerLock = function (opts) { el.__lockCalls.push(opts ?? null); };
}

/** happy-dom does not implement pointer lock / fullscreen / ResizeObserver; stub them. */
function stubBrowserApis(document, window) {
  globalThis.ResizeObserver = class {
    constructor(cb) { this.cb = cb; }
    observe() {}
    unobserve() {}
    disconnect() {}
  };
  // document.pointerLockElement is a read-only getter in happy-dom; shadow it.
  let lockTarget = null;
  Object.defineProperty(document, 'pointerLockElement', {
    configurable: true,
    get: () => lockTarget,
    set: (v) => { lockTarget = v; },
  });
  document.__setPointerLock = (el) => { lockTarget = el; };
  // exitFullscreen is not implemented either.
  document.exitFullscreen = () => Promise.resolve();
  void window;
}

test('pointer lock is requested on the WS canvas, not the detached video', async (t) => {
  const { document, window } = withDom(t);
  installRecordingContext(window);
  stubBrowserApis(document, window);

  const client = new FakeClient();
  const els = buildElements(document);
  recordPointerLock(els.video);

  const ui = new LumenUI(client, els);
  void ui; // construction wires the listeners; nothing else needed.

  // The WS fallback is active: mark the client so #attachWsRenderer swaps the
  // <video> for a canvas (the real production path).
  client.usingWsTransport = true;
  client.dispatchEvent({ type: 'statechange', detail: 'connected' });
  const liveEl = els.videoContainer.querySelector('canvas');
  assert.ok(liveEl, 'a canvas should have replaced the <video> on connect');
  recordPointerLock(liveEl);

  // Simulate fullscreen entry → pointer lock request.
  document.__setPointerLock(null);
  Object.defineProperty(document, 'fullscreenElement', { configurable: true, value: liveEl });
  document.dispatchEvent(new Event('fullscreenchange'));
  await Promise.resolve(); await Promise.resolve();

  assert.ok(liveEl.__lockCalls.length >= 1,
    `expected pointer lock on the canvas, got ${JSON.stringify(liveEl.__lockCalls)}`);
  assert.equal(els.video.__lockCalls.length, 0, 'detached <video> must not receive pointer lock');
});

test('pointer lock change initializes the virtual cursor at canvas centre', async (t) => {
  const { document, window } = withDom(t);
  installRecordingContext(window);
  stubBrowserApis(document, window);

  const client = new FakeClient();
  const els = buildElements(document);
  recordPointerLock(els.video);

  const ui = new LumenUI(client, els);
  void ui;

  // The WS fallback swaps <video> for a 1280x720 canvas.
  client.usingWsTransport = true;
  client.dispatchEvent({ type: 'statechange', detail: 'connected' });
  const canvas = els.videoContainer.querySelector('canvas');
  assert.ok(canvas, 'canvas should replace the <video>');
  canvas.width = 1280;
  canvas.height = 720;
  canvas.getBoundingClientRect = () => ({ left: 0, top: 0, width: 640, height: 360, right: 640, bottom: 360 });

  // Browser acquires pointer lock on the canvas. InputHandler centers the
  // virtual cursor at (w/2, h/2) = (640, 360) compositor pixels and moves the
  // drawn cursor to the matching display coords. With the old code path that
  // used the detached <video> (1920x1080), the center would be (960, 540).
  const moves = [];
  const origMoveTo = CursorManager.prototype.moveTo;
  CursorManager.prototype.moveTo = function (x, y) { moves.push({ x, y }); };
  t.after(() => { CursorManager.prototype.moveTo = origMoveTo; });

  document.__setPointerLock(canvas);
  document.dispatchEvent(new Event('pointerlockchange'));

  assert.equal(moves.length, 1, 'pointer lock should move the cursor once');
  // Canvas is 1280x720 displayed in a 640x360 rect → aspect matches, so the
  // display coords of the compositor centre are exactly half: (320, 180).
  assert.equal(moves[0].x, 320, 'cursor centred on canvas width');
  assert.equal(moves[0].y, 180, 'cursor centred on canvas height');
});

test('fullscreen exit releases pointer lock state and refocuses media', async (t) => {
  const { document, window } = withDom(t);
  installRecordingContext(window);
  stubBrowserApis(document, window);

  const client = new FakeClient();
  const els = buildElements(document);
  recordPointerLock(els.video);

  const ui = new LumenUI(client, els);
  void ui;

  // No canvas: fullscreen exit should target the <video> and call focus().
  let focused = 0;
  els.video.focus = () => { focused++; };
  Object.defineProperty(document, 'fullscreenElement', { configurable: true, value: null });
  document.dispatchEvent(new Event('fullscreenchange'));
  await Promise.resolve(); await Promise.resolve();

  assert.equal(focused, 1, 'exiting fullscreen focuses the media element');
});