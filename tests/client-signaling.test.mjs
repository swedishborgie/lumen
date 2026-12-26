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
  /** Test helper: deliver a server message (fires onmessage AND listeners). */
  receive(msg) {
    const evt = { data: JSON.stringify(msg) };
    this.onmessage?.(evt);
    this.dispatchEvent(new MessageEvent('message', evt));
  }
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

// ── WS-fallback codec switch (settings_applied reconfigures the decoder) ───────

/**
 * Drive a client all the way into the WS fallback transport and return the
 * fakes it created. The server config advertises websocket-only transports so
 * connect() skips RTCPeerConnection entirely.
 */
async function startWsFallback(t, { currentCodec = 'h264' } = {}) {
  const instances = installGlobals(t, {
    configResponse: {
      iceServers: [],
      spaces: false,
      transports: ['websocket'],
      capabilities: { codecs: ['h264', 'av1'], currentCodec, fps: 30 },
    },
  });

  // WebCodecs + WebAudio doubles. VideoDecoder records configure() calls;
  // AudioContext is a no-op stub (the audio unlock listener tolerates it).
  const decoderCalls = [];
  globalThis.VideoDecoder = class {
    constructor(init) { this.init = init; this.state = 'unconfigured'; }
    configure(cfg) { decoderCalls.push(cfg); this.state = 'configured'; }
    close() { this.state = 'closed'; }
    decode() {}
  };
  globalThis.window = globalThis.window ?? new EventTarget();
  globalThis.window.AudioContext = class {
    constructor() { this.state = 'suspended'; }
    resume() { return Promise.resolve(); }
    close() { return Promise.resolve(); }
    addEventListener() {}
    removeEventListener() {}
  };

  const client = new LumenClient();
  // Fire-and-forget: startWsFallback drives the handshake via polling.
  void client.connect('ws://localhost/ws/signal');
  // Let connect() run through: WS open → /api/config fetch → ws fallback.
  await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
  const sigWs = instances.at(-1);
  sigWs.open();

  /** Yield to the event loop until `pred` holds or the budget runs out. */
  async function until(pred, label) {
    for (let i = 0; i < 100; i++) {
      if (pred()) return true;
      await new Promise((r) => setImmediate(r));
    }
    throw new Error(`timed out waiting for ${label}`);
  }

  // The fallback handshake runs inside #startWsFallbackInner: the client sends
  // {type:'ws_transport'} and waits for ws_transport_ready (5s timeout), then
  // opens a second WebSocket for media.
  await until(() => sigWs.sent.some((m) => m.type === 'ws_transport'), 'ws_transport request');
  sigWs.receive({ type: 'ws_transport_ready', session_id: 's1', stream_url: '/ws/stream/s1?token=***' });

  // The media socket is the next WebSocket instance created.
  await until(() => instances.length > 1, 'media socket creation');
  const mediaWs = instances.at(-1);
  assert.notEqual(mediaWs, sigWs, 'fallback should open a separate media socket');
  mediaWs.open();
  // Let #startWsFallbackInner finish (decoder configure, audio setup).
  await until(() => client.state === 'connected', 'connected state');
  return { client, sigWs, mediaWs, decoderCalls };
}

test('settings_applied with a new codec reconfigures the WS-fallback decoder', async (t) => {
  const { client, sigWs, mediaWs, decoderCalls } = await startWsFallback(t);
  assert.equal(client.state, 'connected');
  // Initial configure happened at fallback start.
  assert.equal(decoderCalls.length, 1);
  assert.ok(decoderCalls[0].codec.startsWith('avc1'));

  // Server switches codec; client must reconfigure the decoder for AV1 and
  // ask for a fresh keyframe so it can resync. The onmessage handler is async,
  // so yield to the event loop before asserting.
  sigWs.receive({ type: 'settings_applied', codec: 'av1', fps: 30 });
  for (let i = 0; i < 20; i++) await new Promise((r) => setImmediate(r));
  assert.equal(decoderCalls.length, 2);
  assert.ok(decoderCalls[1].codec.startsWith('av01'), `expected av1 config, got ${JSON.stringify(decoderCalls[1])}`);
  const keyframeReqs = mediaWs.sent.filter((m) => m.type === 'keyframe_request');
  assert.ok(keyframeReqs.length >= 1, 'decoder reconfigure should request a keyframe');
});

test('settings_applied with the same codec leaves the decoder alone', async (t) => {
  const { client, sigWs, decoderCalls } = await startWsFallback(t);
  sigWs.receive({ type: 'settings_applied', codec: 'h264', fps: 60 });
  for (let i = 0; i < 20; i++) await new Promise((r) => setImmediate(r));
  // No codec change → no reconfigure; FPS still updates the cache.
  assert.equal(decoderCalls.length, 1);
  assert.equal(client.capabilities.fps, 60);
});

test('settings_applied with an undecodable codec disconnects the client', async (t) => {
  const { client, sigWs } = await startWsFallback(t);
  // VP9 is a valid server codec but not decodable over raw WS framing.
  sigWs.receive({ type: 'settings_applied', codec: 'vp9', fps: 30 });
  for (let i = 0; i < 20; i++) await new Promise((r) => setImmediate(r));
  assert.equal(client.state, 'idle');
});
