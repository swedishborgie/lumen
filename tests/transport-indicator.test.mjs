/**
 * Unit tests for the read-only transport indicator (web/ui/transport-indicator.mjs).
 *
 * The tray must show which media transport is active — WebRTC normally, or the
 * WebSocket fallback after ICE failure — with no way to change it. These tests
 * cover the display states: hidden when idle, WebRTC label when connected,
 * fallback label + distinct styling on the WS path.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { withDom } from './fixtures/dom.mjs';

const { updateTransportIndicator, TRANSPORT_LABELS } = await import('../web/ui/transport-indicator.mjs');

/** Build a row + badge pair like index.html does. */
function buildElements(document) {
  const row = document.createElement('div');
  row.id = 'transport-row';
  const badge = document.createElement('span');
  badge.id = 'transport-value';
  row.appendChild(badge);
  document.body.appendChild(row);
  return { row, badge };
}

test('hidden with a dash when no transport is active', (t) => {
  const { document } = withDom(t);
  const { row, badge } = buildElements(document);

  updateTransportIndicator(row, badge, 'none');
  assert.equal(row.hidden, true);
  assert.equal(badge.textContent, '—');
});

test('shows the WebRTC label when connected over WebRTC', (t) => {
  const { document } = withDom(t);
  const { row, badge } = buildElements(document);

  updateTransportIndicator(row, badge, 'webrtc');
  assert.equal(row.hidden, false);
  assert.equal(badge.textContent, 'WebRTC');
  assert.equal(badge.className, 'transport-badge');
});

test('shows the fallback label and distinct styling on the WS path', (t) => {
  const { document } = withDom(t);
  const { row, badge } = buildElements(document);

  updateTransportIndicator(row, badge, 'websocket');
  assert.equal(row.hidden, false);
  assert.equal(badge.textContent, TRANSPORT_LABELS.websocket);
  assert.equal(badge.className, 'transport-badge ws');
});

test('switching transports updates the same elements in place', (t) => {
  const { document } = withDom(t);
  const { row, badge } = buildElements(document);

  updateTransportIndicator(row, badge, 'webrtc');
  assert.equal(badge.textContent, 'WebRTC');
  // ICE fails → client emits transportchange('websocket').
  updateTransportIndicator(row, badge, 'websocket');
  assert.equal(badge.textContent, 'WebSocket (fallback)');
  assert.equal(badge.className, 'transport-badge ws');
  // Session ends → row hides again.
  updateTransportIndicator(row, badge, 'none');
  assert.equal(row.hidden, true);
});

test('labels cover exactly the two real transports', () => {
  assert.deepEqual(Object.keys(TRANSPORT_LABELS).sort(), ['webrtc', 'websocket']);
});