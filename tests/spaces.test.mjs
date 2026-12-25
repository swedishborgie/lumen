/**
 * Unit tests for installSpacesPicker (web/ui/spaces.mjs).
 *
 * Runs against a real happy-dom document via withDom: the picker DOM is built
 * in the fixture, events are dispatched for real, and assertions check the
 * rendered list, status text, aria state, and inert/focus bookkeeping. The
 * client is a recording EventTarget fake — requestSpaces() returns a scripted
 * boolean so tests control the "did the switch actually start?" branch.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { withDom } from './fixtures/dom.mjs';

const { installSpacesPicker } = await import('../web/ui/spaces.mjs');

/** Minimal picker markup matching web/index.html's #spaces-picker section. */
function buildPicker(document) {
  const picker = document.createElement('section');
  picker.id = 'spaces-picker';
  picker.hidden = true;
  const list = document.createElement('div');
  list.id = 'spaces-list';
  const status = document.createElement('p');
  status.id = 'spaces-status';
  picker.append(list, status);
  document.body.appendChild(picker);
  return { picker, list, status };
}

/** Fake client: records requestSpaces calls, dispatches events like LumenClient. */
function makeClient(opts) {
  // Use the happy-dom window's EventTarget/CustomEvent so dispatchEvent and
  // the event constructors come from the same realm as the DOM under test.
  const win = globalThis.window;
  const client = new win.EventTarget();
  client.spacesEnabled = opts?.spacesEnabled ?? true;
  client.requests = [];
  client.nextResult = true;
  client.requestSpaces = (id) => {
    client.requests.push(id);
    return client.nextResult;
  };
  return client;
}

/** Deliver a spaceschange event with the given detail. */
function emitSpaces(client, detail) {
  client.dispatchEvent(new CustomEvent('spaceschange', { detail }));
}

/** Deliver a statechange event with the given detail string. */
function emitState(client, detail) {
  client.dispatchEvent(new CustomEvent('statechange', { detail }));
}

// Active-ness is carried by state.active, not per-space flags.
const SPACES = [
  { id: 'workspace:1', name: '1', windows: 2 },
  { id: 'workspace:2', name: '2', windows: 1 },
];

// ── visibility follows connection state ─────────────────────────────────────────

test('picker is hidden until connected, shown on connect, cleared on disconnect', (t) => {
  const { document } = withDom(t);
  const client = makeClient();
  const { picker, list, status } = buildPicker(document);
  installSpacesPicker(client, picker, document.createElement('video'), () => {});

  assert.equal(picker.hidden, true, 'starts hidden');

  emitState(client, 'connected');
  assert.equal(picker.hidden, false, 'visible once connected');
  assert.deepEqual(client.requests, [undefined], 'connection triggers a space list request');

  emitState(client, 'disconnected');
  assert.equal(picker.hidden, true);
  assert.equal(list.childElementCount, 0, 'list cleared on disconnect');
  assert.equal(status.textContent, '');
});

test('picker stays hidden when spaces are disabled even while connected', (t) => {
  const { document } = withDom(t);
  const client = makeClient({ spacesEnabled: false });
  const { picker } = buildPicker(document);
  installSpacesPicker(client, picker, document.createElement('video'), () => {});

  emitState(client, 'connected');
  assert.equal(picker.hidden, true);
});

// ── list rendering ──────────────────────────────────────────────────────────────

test('spaceschange renders one button per space with labels and counts', (t) => {
  const { document } = withDom(t);
  const client = makeClient();
  const { picker, list } = buildPicker(document);
  installSpacesPicker(client, picker, document.createElement('video'), () => {});

  emitState(client, 'connected');
  emitSpaces(client, { type: 'spaces_updated', state: { spaces: SPACES, active: 'workspace:2' }, selected: null });

  const buttons = list.querySelectorAll('button');
  assert.equal(buttons.length, 2);
  assert.equal(buttons[0].textContent.includes('Desktop 1'), true);
  assert.equal(buttons[0].querySelector('small').textContent, '2 windows');
  assert.equal(buttons[1].textContent.includes('Desktop 2'), true);
  // The active space's subtitle is replaced by "Showing now".
  assert.equal(buttons[1].querySelector('small').textContent, 'Showing now');
  assert.equal(buttons[1].getAttribute('aria-current'), 'true', 'active space marked');
  assert.equal(buttons[0].hasAttribute('aria-current'), false);
});

test('non-numeric names are passed through with special: prefix stripped', (t) => {
  const { document } = withDom(t);
  const client = makeClient();
  const { picker, list } = buildPicker(document);
  installSpacesPicker(client, picker, document.createElement('video'), () => {});

  emitState(client, 'connected');
  emitSpaces(client, {
    type: 'spaces_updated',
    state: { spaces: [{ id: 'special:scratchpad', name: 'special:scratchpad', windows: 0 }], active: 'special:scratchpad' },
    selected: null,
  });

  const button = list.querySelector('button');
  assert.equal(button.textContent.includes('scratchpad'), true);
  assert.equal(button.textContent.includes('special:'), false);
});

test('empty space list shows the "No spaces found." status', (t) => {
  const { document } = withDom(t);
  const client = makeClient();
  const { picker, list, status } = buildPicker(document);
  installSpacesPicker(client, picker, document.createElement('video'), () => {});

  emitState(client, 'connected');
  emitSpaces(client, { type: 'spaces_updated', state: { spaces: [], active: null }, selected: null });

  assert.equal(list.childElementCount, 0);
  assert.equal(status.textContent, 'No spaces found.');
});

// ── switching flow ───────────────────────────────────────────────────────────────

test('clicking a space requests the switch and marks the picker busy', (t) => {
  const { document } = withDom(t);
  const client = makeClient();
  const video = document.createElement('video');
  const { picker, list, status } = buildPicker(document);
  installSpacesPicker(client, picker, video, () => {});

  emitState(client, 'connected');
  emitSpaces(client, { type: 'spaces_updated', state: { spaces: SPACES, active: 'workspace:2' }, selected: null });

  list.querySelector('button').click(); // Desktop 1 (id workspace:1)

  assert.deepEqual(client.requests, [undefined, 'workspace:1']);
  assert.equal(picker.getAttribute('aria-busy'), 'true');
  assert.equal(status.textContent.includes('Opening Desktop 1'), true);
  assert.equal(video.inert, true, 'video inert while switching');
  assert.equal(list.inert, true);
});

test('a refused switch (requestSpaces false) does not enter busy state', (t) => {
  const { document } = withDom(t);
  const client = makeClient();
  client.nextResult = false; // socket closed / server rejected
  const video = document.createElement('video');
  const { picker, list } = buildPicker(document);
  installSpacesPicker(client, picker, video, () => {});

  emitState(client, 'connected');
  emitSpaces(client, { type: 'spaces_updated', state: { spaces: SPACES, active: 'workspace:2' }, selected: null });

  list.querySelector('button').click();
  assert.equal(picker.hasAttribute('aria-busy'), false);
  assert.equal(video.inert, false);
});

test('switch completion closes the tray and unfreezes the video', async (t) => {
  const { document } = withDom(t);
  const client = makeClient();
  const video = document.createElement('video');
  let closed = 0;
  const { picker, list, status } = buildPicker(document);
  installSpacesPicker(client, picker, video, () => { closed++; });

  emitState(client, 'connected');
  emitSpaces(client, { type: 'spaces_updated', state: { spaces: SPACES, active: 'workspace:2' }, selected: null });
  list.querySelector('button').click();
  assert.equal(closed, 0, 'tray stays open during the switch');

  // Server confirms the selection landed.
  emitSpaces(client, {
    type: 'spaces_updated',
    state: { spaces: SPACES, active: 'workspace:1' },
    selected: 'workspace:1',
  });

  assert.equal(closed, 1, 'tray closed on confirmation');
  // finishSwitch runs via requestVideoFrameCallback or the 400ms fallback;
  // happy-dom video has no rVFC, so wait out the timer.
  await new Promise(r => setTimeout(r, 450));
  assert.equal(picker.hasAttribute('aria-busy'), false);
  assert.equal(video.inert, false);
  assert.equal(status.textContent, '');
});

// ── error path ───────────────────────────────────────────────────────────────────

test('spaces_error surfaces the message and clears busy state', (t) => {
  const { document } = withDom(t);
  const client = makeClient();
  const video = document.createElement('video');
  const { picker, list, status } = buildPicker(document);
  installSpacesPicker(client, picker, video, () => {});

  emitState(client, 'connected');
  emitSpaces(client, { type: 'spaces_updated', state: { spaces: SPACES, active: 'workspace:2' }, selected: null });
  list.querySelector('button').click(); // now busy

  emitSpaces(client, { type: 'spaces_error', message: 'compositor rejected switch' });

  assert.equal(status.textContent, 'compositor rejected switch');
  assert.equal(picker.hasAttribute('aria-busy'), false);
  assert.equal(video.inert, false);
});

// ── re-request while visible ─────────────────────────────────────────────────────

test('requestList is a no-op while the picker is hidden', (t) => {
  const { document } = withDom(t);
  const client = makeClient();
  const { picker } = buildPicker(document);
  const requestList = installSpacesPicker(client, picker, document.createElement('video'), () => {});

  requestList(); // picker.hidden === true
  assert.deepEqual(client.requests, []);

  emitState(client, 'connected');
  client.requests.length = 0;
  requestList(); // now visible → re-requests
  assert.deepEqual(client.requests, [undefined]);
});