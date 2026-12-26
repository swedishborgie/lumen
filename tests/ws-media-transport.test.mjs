import { test, describe } from 'node:test';
import assert from 'node:assert/strict';
import {
  decodeFrame,
  webcodecsConfig,
  WsMediaTransport,
  FRAME_VIDEO_KEY,
  FRAME_VIDEO_DELTA,
  FRAME_AUDIO_OPUS,
} from '../web/ws-media-transport.mjs';

/** Build a wire frame: [kind u8][pts_ms u32 BE][payload]. */
function wire(kind, ptsMs, payload) {
  const buf = new Uint8Array(5 + payload.length);
  const view = new DataView(buf.buffer);
  view.setUint8(0, kind);
  view.setUint32(1, ptsMs);
  buf.set(payload, 5);
  return buf;
}

describe('decodeFrame', () => {
  test('decodes a video keyframe', () => {
    const payload = new Uint8Array([0, 0, 0, 1, 0x67, 0x42]);
    const frame = decodeFrame(wire(FRAME_VIDEO_KEY, 12345, payload));
    assert.equal(frame.kind, FRAME_VIDEO_KEY);
    assert.equal(frame.ptsMs, 12345);
    assert.deepEqual(frame.payload, payload);
  });

  test('decodes an audio packet', () => {
    const payload = new Uint8Array([0xf8, 0xff, 0xfe]);
    const frame = decodeFrame(wire(FRAME_AUDIO_OPUS, 999, payload));
    assert.equal(frame.kind, FRAME_AUDIO_OPUS);
    assert.equal(frame.ptsMs, 999);
  });

  test('handles large pts (wraps at 2^32 like the Rust side)', () => {
    const frame = decodeFrame(wire(FRAME_VIDEO_DELTA, 0xffffffff, new Uint8Array([1])));
    assert.equal(frame.ptsMs, 0xffffffff);
  });

  test('rejects truncated headers', () => {
    assert.equal(decodeFrame(new Uint8Array([1, 2])), null);
    assert.equal(decodeFrame(new Uint8Array([])), null);
  });

  test('rejects unknown kind bytes', () => {
    assert.equal(decodeFrame(wire(99, 0, new Uint8Array([1]))), null);
  });

  test('accepts zero-length payloads (header-only frame)', () => {
    const frame = decodeFrame(wire(FRAME_VIDEO_KEY, 7, new Uint8Array(0)));
    assert.equal(frame.kind, FRAME_VIDEO_KEY);
    assert.equal(frame.payload.length, 0);
  });

  test('works with ArrayBuffer input (WebSocket binaryType arraybuffer)', () => {
    const bytes = wire(FRAME_VIDEO_DELTA, 42, new Uint8Array([9]));
    const frame = decodeFrame(bytes.buffer.slice(0));
    assert.equal(frame.kind, FRAME_VIDEO_DELTA);
    assert.equal(frame.ptsMs, 42);
  });
});

describe('webcodecsConfig', () => {
  test('maps known codecs', () => {
    assert.ok(webcodecsConfig('h264').codec.startsWith('avc1'));
    assert.ok(webcodecsConfig('h265').codec.startsWith('hvc1'));
    assert.ok(webcodecsConfig('av1').codec.startsWith('av01'));
  });

  test('returns null for unknown and unsupported codecs', () => {
    assert.equal(webcodecsConfig('unknown'), null);
    assert.equal(webcodecsConfig(undefined), null);
    // VP9 is a valid server codec but not decodable over this raw framing;
    // the config must refuse rather than mislabel it as vp8.
    assert.equal(webcodecsConfig('vp9'), null);
  });

  test('is case-insensitive', () => {
    assert.ok(webcodecsConfig('H264'));
    assert.ok(webcodecsConfig('Av1'));
  });
});

describe('WsMediaTransport', () => {
  /** Minimal WebSocket double: records sends, allows scripted messages. */
  class FakeWebSocket {
    static OPEN = 1;
    static instances = [];
    url; binaryType = 'text'; readyState = 0;
    onmessage = null; onclose = null; onerror = null;
    #listeners = {};
    sent = [];
    constructor(url) {
      this.url = url;
      FakeWebSocket.instances.push(this);
    }
    addEventListener(type, fn) { (this.#listeners[type] ??= []).push(fn); }
    removeEventListener() {}
    send(data) { this.sent.push(data); }
    close() { this.readyState = 3; this.onclose?.(); }
    /** Test helper: simulate server → client message. */
    emitMessage(data) { this.onmessage?.({ data }); }
    /** Test helper: complete the open handshake. */
    succeedOpen() { this.readyState = 1; this.#listeners.open?.forEach((f) => f()); }
  }

  test('connects with a relative URL against location.host', async () => {
    FakeWebSocket.instances = [];
    globalThis.WebSocket = FakeWebSocket;
    globalThis.location = { protocol: 'https:', host: 'lumen.test' };
    const t = new WsMediaTransport();
    const p = t.connect('/ws/stream/abc');
    FakeWebSocket.instances[0].succeedOpen();
    await p;
    assert.equal(FakeWebSocket.instances[0].url, 'wss://lumen.test/ws/stream/abc');
    t.close();
  });

  test('passes absolute ws:// URLs through unchanged', async () => {
    FakeWebSocket.instances = [];
    globalThis.WebSocket = FakeWebSocket;
    const t = new WsMediaTransport();
    const p = t.connect('ws://other:1234/x');
    FakeWebSocket.instances[0].succeedOpen();
    await p;
    assert.equal(FakeWebSocket.instances[0].url, 'ws://other:1234/x');
    t.close();
  });

  test('dispatches decoded frames as events', async () => {
    FakeWebSocket.instances = [];
    globalThis.WebSocket = FakeWebSocket;
    const t = new WsMediaTransport();
    const p = t.connect('/ws/stream/x');
    const ws = FakeWebSocket.instances[0];
    ws.succeedOpen();
    await p;

    const frames = [];
    t.addEventListener('frame', (e) => frames.push(e.detail));
    ws.emitMessage(wire(FRAME_VIDEO_KEY, 555, new Uint8Array([1, 2, 3])));
    assert.equal(frames.length, 1);
    assert.equal(frames[0].kind, FRAME_VIDEO_KEY);
    assert.equal(frames[0].ptsMs, 555);
    t.close();
  });

  test('sends JSON objects and strings', async () => {
    FakeWebSocket.instances = [];
    globalThis.WebSocket = FakeWebSocket;
    const t = new WsMediaTransport();
    const p = t.connect('/ws/stream/x');
    const ws = FakeWebSocket.instances[0];
    ws.succeedOpen();
    await p;

    t.send({ type: 'keyframe_request' });
    t.send('{"raw":true}');
    assert.deepEqual(JSON.parse(ws.sent[0]), { type: 'keyframe_request' });
    assert.equal(ws.sent[1], '{"raw":true}');
    t.close();
  });

  test('does not send when socket is closed', async () => {
    FakeWebSocket.instances = [];
    globalThis.WebSocket = FakeWebSocket;
    const t = new WsMediaTransport();
    const p = t.connect('/ws/stream/x');
    const ws = FakeWebSocket.instances[0];
    ws.succeedOpen();
    await p;
    ws.readyState = 3;
    t.send({ type: 'keyframe_request' });
    assert.equal(ws.sent.length, 0);
    t.close();
  });

  test('routes text frames as control events, not media frames', async () => {
    FakeWebSocket.instances = [];
    globalThis.WebSocket = FakeWebSocket;
    const t = new WsMediaTransport();
    const p = t.connect('/ws/stream/x');
    const ws = FakeWebSocket.instances[0];
    ws.succeedOpen();
    await p;

    const controls = [];
    const frames = [];
    t.addEventListener('control', (e) => controls.push(e.detail));
    t.addEventListener('frame', (e) => frames.push(e.detail));

    // Cursor update: server sends control JSON as a TEXT frame.
    ws.emitMessage(JSON.stringify({ type: 'cursor_update', x: 10, y: 20 }));
    assert.equal(controls.length, 1);
    assert.equal(controls[0].type, 'cursor_update');
    assert.equal(frames.length, 0, 'text frames must not reach the frame handler');

    // Malformed JSON is dropped, never thrown.
    ws.emitMessage('{not json');
    assert.equal(controls.length, 1);

    // Binary media still flows to the frame handler only.
    ws.emitMessage(wire(FRAME_VIDEO_DELTA, 1, new Uint8Array([7])));
    assert.equal(frames.length, 1);
    assert.equal(controls.length, 1);
    t.close();
  });
});
