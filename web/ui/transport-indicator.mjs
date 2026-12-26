/**
 * transport-indicator.mjs — Read-only display of the active media transport.
 *
 * The tray shows which transport is carrying media (WebRTC by default, or the
 * WebSocket fallback after ICE failure). There is deliberately no control to
 * change it: transport selection happens inside LumenClient when ICE fails.
 *
 * Pure DOM-update function so the display logic can be unit-tested without
 * instantiating the whole UI.
 */

/** Transport labels shown in the tray. */
export const TRANSPORT_LABELS = Object.freeze({
  webrtc:    'WebRTC',
  websocket: 'WebSocket (fallback)',
});

/**
 * Update the transport indicator row and badge for the given transport.
 *
 * @param {{ hidden?: boolean }} row   The #transport-row element.
 * @param {HTMLElement} badge          The #transport-value element.
 * @param {'webrtc'|'websocket'|'none'} transport  'none' hides the row.
 */
export function updateTransportIndicator(row, badge, transport) {
  const active = transport !== 'none';
  row.hidden = !active;
  if (!active) {
    badge.textContent = '—';
    badge.className = 'transport-badge';
    return;
  }
  badge.textContent = TRANSPORT_LABELS[transport] ?? transport;
  // The WebSocket fallback gets a distinct (warm) colour so it is obvious at
  // a glance that the session is on the fallback path.
  badge.className = transport === 'websocket' ? 'transport-badge ws' : 'transport-badge';
}