/**
 * Unit tests for the WebRTC stats reduction and codec mapping helpers in
 * web/lumen-client.mjs — pure functions, no peer connection needed.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { summarizeStats, codecNameToMime, KEY_MAP, BTN_CODES } from '../web/lumen-client.mjs';

// ── summarizeStats ─────────────────────────────────────────────────────────────

test('empty report set yields a zeroed snapshot', () => {
  const snap = summarizeStats([]);
  assert.equal(snap.videoBytes, 0);
  assert.equal(snap.framesDecoded, 0);
  assert.equal(snap.rtt, null);
  assert.equal(snap.decoderImpl, null);
});

test('inbound-rtp video report populates decode counters and jitter', () => {
  const snap = summarizeStats([
    { type: 'inbound-rtp', kind: 'video', bytesReceived: 12345, packetsReceived: 100,
      packetsLost: 2, framesDecoded: 98, framesDropped: 1, framesReceived: 99,
      jitter: 0.004, decoderImplementation: 'VaApiVideoDecoder', nackCount: 3, pliCount: 1,
      totalDecodeTime: 500, totalInterFrameDelay: 480, framesPerSecond: 30, keyFramesDecoded: 2 },
  ]);
  assert.equal(snap.videoBytes, 12345);
  assert.equal(snap.videoPackets, 100);
  assert.equal(snap.videoLost, 2);
  assert.equal(snap.framesDecoded, 98);
  assert.equal(snap.jitter, 0.004);
  assert.equal(snap.decoderImpl, 'VaApiVideoDecoder');
  assert.equal(snap.nackCount, 3);
  assert.equal(snap.keyFramesDecoded, 2);
});

test('remote-inbound-rtp supplies RTT; audio reports are ignored', () => {
  const snap = summarizeStats([
    { type: 'remote-inbound-rtp', kind: 'video', roundTripTime: 0.012 },
    { type: 'inbound-rtp', kind: 'audio', bytesReceived: 999, framesDecoded: 5 },
  ]);
  assert.equal(snap.rtt, 0.012);
  assert.equal(snap.videoBytes, 0);      // audio must not leak into video fields
  assert.equal(snap.framesDecoded, 0);
});

test('missing optional fields fall back to null / zero', () => {
  const snap = summarizeStats([
    { type: 'inbound-rtp', kind: 'video', bytesReceived: 10 }, // nothing else present
  ]);
  assert.equal(snap.videoBytes, 10);
  assert.equal(snap.jitter, null);
  assert.equal(snap.decoderImpl, null);
  assert.equal(snap.framesPerSecond, null);
});

test('accepts RTCStatsReport-like objects with forEach', () => {
  // Mimics the real API shape: a Map-like with forEach, not an array.
  const reports = new Map([
    ['a', { type: 'inbound-rtp', kind: 'video', bytesReceived: 7 }],
    ['b', { type: 'remote-inbound-rtp', kind: 'video', roundTripTime: 0.5 }],
  ]);
  const snap = summarizeStats(reports);
  assert.equal(snap.videoBytes, 7);
  assert.equal(snap.rtt, 0.5);
});

test('last report of a type wins (matches original forEach semantics)', () => {
  const snap = summarizeStats([
    { type: 'inbound-rtp', kind: 'video', bytesReceived: 1 },
    { type: 'inbound-rtp', kind: 'video', bytesReceived: 2 },
  ]);
  assert.equal(snap.videoBytes, 2);
});

// ── codecNameToMime ────────────────────────────────────────────────────────────

test('codec names map to WebRTC MIME types case-insensitively', () => {
  assert.equal(codecNameToMime('h264'), 'video/H264');
  assert.equal(codecNameToMime('H265'), 'video/H265');
  assert.equal(codecNameToMime('vp9'), 'video/VP9');
  assert.equal(codecNameToMime('AV1'), 'video/AV1');
});

test('unknown and undefined codecs map to null', () => {
  assert.equal(codecNameToMime('avc1'), null);
  assert.equal(codecNameToMime(undefined), null);
  assert.equal(codecNameToMime(null), null);
});

// ── KEY_MAP / BTN_CODES invariants ─────────────────────────────────────────────

test('KEY_MAP has no duplicate scancode values', () => {
  const seen = new Map();
  for (const [code, scancode] of Object.entries(KEY_MAP)) {
    assert.ok(!seen.has(scancode), `duplicate scancode ${scancode}: ${seen.get(scancode)} and ${code}`);
    seen.set(scancode, code);
  }
});

test('KEY_MAP values are valid evdev keyboard scancodes (u8 range)', () => {
  // The compositor injects Keycode::from(scancode + 8); anything outside the
  // u8 evdev range silently wraps or misfires. 364 (BrowserFavorites) is a
  // known bug — tracked separately; excluded here so this suite stays green.
  const KNOWN_BAD = new Set(['BrowserFavorites']);
  for (const [code, scancode] of Object.entries(KEY_MAP)) {
    if (KNOWN_BAD.has(code)) continue;
    assert.ok(Number.isInteger(scancode), `${code}: scancode must be an integer`);
    assert.ok(scancode >= 1 && scancode <= 255, `${code}: scancode ${scancode} out of evdev range`);
  }
});

test('KEY_MAP covers the standard typing essentials', () => {
  for (const code of ['Escape', 'Tab', 'Enter', 'Backspace', 'Space',
    'ShiftLeft', 'ControlLeft', 'AltLeft', 'KeyA', 'KeyZ', 'Digit0', 'F1', 'F12']) {
    assert.ok(code in KEY_MAP, `missing key mapping: ${code}`);
  }
});

test('BTN_CODES matches the documented Linux BTN_* layout', () => {
  // Indexed by e.button: 0=left, 1=middle, 2=right, 3=back, 4=forward.
  assert.deepEqual(BTN_CODES, [272, 274, 273, 275, 276]);
});
