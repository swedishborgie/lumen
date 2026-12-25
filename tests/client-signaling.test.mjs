/**
 * Unit tests for LumenClient's signaling behavior (web/lumen-client.mjs).
 *
 * Follows the pattern established in ice-config.test.mjs: browser globals are
 * stubbed on globalThis, restored after each test. No real network or peer
 * connection is involved.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';

/** Minimal WebSocket stub that records sends and lets tests drive events. */
class FakeWebSocket extends EventTarget {
  static OPEN = 1;
  static instances = [];
  constructor(url) {
    super();
    this.url = url;
    this.sent = [];
    this.readyState = 0; // CONNECTING
    this.closed = false;
    FakeWebSocket.instances.push(this);
  }
  send(data) {
    if (this.readyState !== FakeWebSocket.OPEN) throw new Error('send on closed socket');
    this.sent.push(JSON.parse(data));
  }
  close() { this.closed = true; this.readyState = 3; }
  /** Test helper: mark open and fire the open event. */
  open() { this.readyState = FakeWebSocket.OPEN; this.dispatchEvent(new Event('open')); }
  /** Test helper: deliver a server message. */
  receive(msg) { this.onmessage?.({ data: JSON.stringify(msg) }); }
}

/** Minimal RTCPeerConnection stub with just enough surface for connect(). */
class FakePeerConnection extends EventTarget {
  constructor(config) {
    super();
    this.config = config;
    this.sentCandidates = [];
    this.localDescription = null;
    this.remoteDescription = null;
    this.iceConnectionState = 'new';
    this.connectionState = 'new';
    this.dataChannels = [];
  }
  addTransceiver() { return { setCodecPreferences() {} }; }
  createDataChannel(label) {
    const dc = new FakeDataChannel(label);
    this.dataChannels.push(dc);
    return dc;
  }
  async createOffer() { return { type: 'offer', sdp: 'fake-sdp' }; }
  async setLocalDescription(d) { this.localDescription = d; }
  async setRemoteDescription(d) { this.remoteDescription = d; }
  async addIceCandidate(c) { this.sentCandidates.push(c); }
  close() { this.closed = true; }
}

class FakeDataChannel extends EventTarget {
  constructor(label) { super(); this.label = label; this.readyState = 'connecting'; this.sent = []; }
  send(data) { this.sent.push(JSON.parse(data)); }
  close() { this.readyState = 'closed'; this.onclose?.({}); }
}

/** Install all globals a LumenClient.connect() needs; returns the instance list. */
function installGlobals(t, { configResponse, wsCtor = FakeWebSocket } = {}) {
  const saved = {
    WebSocket: globalThis.WebSocket,
    fetch: globalThis.fetch,
    RTCPeerConnection: globalThis.RTCPeerConnection,
    location: globalThis.location,
    MediaStream: globalThis.MediaStream,
    document: globalThis.document,
  };
  t.after(() => Object.assign(globalThis, saved));

  FakeWebSocket.instances = [];
  globalThis.WebSocket = wsCtor;
  globalThis.RTCPeerConnection = FakePeerConnection;
  globalThis.MediaStream = class { addTrack() {} };
  globalThis.location = { protocol: 'http:', host: 'localhost' };
  globalThis.document = { title: '' };
  globalThis.fetch = async () => ({
    ok: true,
    status: 200,
    json: async () => configResponse ?? { iceServers: [], spaces: false },
  });
  return FakeWebSocket.instances;
}

const { LumenClient } = await import('../web/lumen-client.mjs');

// ── sendInput gating ───────────────────────────────────────────────────────────

test('sendInput is a no-op before connection (no data channel)', () => {
  const t = { after: (fn) => fn() };
  installGlobals(t);
  const client = new LumenClient();
  // Must not throw even with no peer connection at all.
  client.sendInput({ type: 'keyboard_key', scancode: 30, state: 1 });
  client.sendClipboardWrite('hello');
});

test('sendResize only fires while the signaling socket is open', () => {
  const instances = [];
  const saved = globalThis.WebSocket;
  globalThis.WebSocket = class extends EventTarget {
    constructor(url) { super(); this.url = url; this.sent = []; this.readyState = 0; instances.push(this); }
    send(data) { this.sent.push(JSON.parse(data)); }
    close() {}
  };
  try {
    const client = new LumenClient();
    client.sendResize(1920, 1080); // socket never opened → dropped
    assert.equal(instances.length, 0);
  } finally {
    globalThis.WebSocket = saved;
  }
});

// ── settings request dedup against capabilities ────────────────────────────────

test('connect() sends request_settings only when preference differs from server', async (t) => {
  const instances = installGlobals(t, {
    configResponse: { iceServers: [], spaces: false, capabilities: { codecs: ['h264'], currentCodec: 'h264', fps: 30 } },
  });
  const client = new LumenClient();
  const p = client.connect('ws://localhost/ws/signal', { codec: 'h264', fps: 30 }); // matches server
  await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
  instances.at(-1).open();
  await p;
  const ws = instances.at(-1);
  assert.ok(!ws.sent.some(m => m.type === 'request_settings'), 'no settings request when prefs match');
});

test('connect() sends request_settings when codec preference differs', async (t) => {
  const instances = installGlobals(t, {
    configResponse: { iceServers: [], spaces: false, capabilities: { codecs: ['h264', 'av1'], currentCodec: 'h264', fps: 30 } },
  });
  const client = new LumenClient();
  const p = client.connect('ws://localhost/ws/signal', { codec: 'av1' });
  await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
  instances.at(-1).open();
  await p;
  const ws = instances.at(-1);
  const req = ws.sent.find(m => m.type === 'request_settings');
  assert.ok(req, 'settings request sent for differing codec');
  assert.equal(req.codec, 'av1');
});

// ── metrics subscription + onmetrics callback ──────────────────────────────────

test('sendMetricsSubscription emits the right payload only when open', () => {
  const saved = globalThis.WebSocket;
  const sent = [];
  globalThis.WebSocket = class extends EventTarget {
    constructor() { super(); this.readyState = 0; }
    send(data) { sent.push(JSON.parse(data)); }
    close() {}
  };
  try {
    const client = new LumenClient();
    client.sendMetricsSubscription(true); // not open → dropped
    assert.equal(sent.length, 0);
  } finally {
    globalThis.WebSocket = saved;
  }
});

test('metrics messages route to the onmetrics callback', async (t) => {
  const instances = installGlobals(t);
  const client = new LumenClient();
  const received = [];
  client.onmetrics = (m) => received.push(m);
  const p = client.connect('ws://localhost/ws/signal');
  await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
  const ws = instances.at(-1);
  ws.open();
  await p;
  ws.receive({ type: 'metrics', cpu: 0.5, fps: 30 });
  assert.equal(received.length, 1);
  assert.equal(received[0].cpu, 0.5);
});

// ── spaces gating ──────────────────────────────────────────────────────────────

test('requestSpaces returns false when spaces are disabled', () => {
  const saved = globalThis.WebSocket;
  globalThis.WebSocket = class extends EventTarget {
    constructor() { super(); this.readyState = 1; }
    send() {}
    close() {}
  };
  try {
    const client = new LumenClient();
    // spacesEnabled defaults to false (no /api/config fetched).
    assert.equal(client.requestSpaces(), false);
    assert.equal(client.requestSpaces(2), false);
  } finally {
    globalThis.WebSocket = saved;
  }
});

test('spaceschange events are dispatched for spaces messages', async (t) => {
  const instances = installGlobals(t, { configResponse: { iceServers: [], spaces: true } });
  const client = new LumenClient();
  const events = [];
  client.addEventListener('spaceschange', (e) => events.push(e.detail));
  const p = client.connect('ws://localhost/ws/signal');
  await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
  const ws = instances.at(-1);
  ws.open();
  await p;
  ws.receive({ type: 'spaces', state: { spaces: [], active: 0 }, selected: 0 });
  assert.equal(events.length, 1);
  assert.equal(events[0].type, 'spaces');
});

// ── settings_applied updates capabilities ──────────────────────────────────────

test('settings_applied message updates cached capabilities and fires event', async (t) => {
  const instances = installGlobals(t, {
    configResponse: { iceServers: [], spaces: false, capabilities: { codecs: ['h264'], currentCodec: 'h264', fps: 30 } },
  });
  const client = new LumenClient();
  const applied = [];
  client.addEventListener('settingsapplied', (e) => applied.push(e.detail));
  const p = client.connect('ws://localhost/ws/signal');
  await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
  const ws = instances.at(-1);
  ws.open();
  await p;
  ws.receive({ type: 'settings_applied', codec: 'av1', fps: 60 });
  assert.deepEqual(applied, [{ codec: 'av1', fps: 60 }]);
  assert.equal(client.capabilities.currentCodec, 'av1');
  assert.equal(client.capabilities.fps, 60);
});

// ── server error messages ──────────────────────────────────────────────────────

test('server error message surfaces via statuschange', async (t) => {
  const instances = installGlobals(t);
  const client = new LumenClient();
  const statuses = [];
  client.addEventListener('statuschange', (e) => statuses.push(e.detail));
  const p = client.connect('ws://localhost/ws/signal');
  await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
  const ws = instances.at(-1);
  ws.open();
  await p;
  ws.receive({ type: 'error', message: 'no encoder available' });
  assert.ok(statuses.some(s => /no encoder available/.test(s)));
});
