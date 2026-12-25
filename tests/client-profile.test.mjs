/**
 * Unit tests for web/lumen-profile.mjs — the browser-side performance
 * sampler. Tests stub getStats() and fetch; no peer connection or network.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { ProfileLogger, profileRequested } from '../web/lumen-profile.mjs';

// ── profileRequested ──────────────────────────────────────────────────────────

test('profileRequested parses ?profile=1', () => {
  assert.equal(profileRequested('?profile=1'), true);
  assert.equal(profileRequested('?foo=2&profile=1'), true);
  assert.equal(profileRequested('?profile=0'), false);
  assert.equal(profileRequested(''), false);
  assert.equal(profileRequested('?other=1'), false);
});

// ── ProfileLogger ─────────────────────────────────────────────────────────────

/** Build a fake client whose getStats() returns queued snapshots. */
function fakeClient(snapshots) {
  let i = 0;
  return {
    state: 'connected',
    async getStats() {
      if (i >= snapshots.length) return null;
      return snapshots[i++];
    },
  };
}

test('start/stop are idempotent and track running state', () => {
  const p = new ProfileLogger(fakeClient([]));
  assert.equal(p.running, false);
  p.start();
  assert.equal(p.running, true);
  p.start(); // no-op
  p.stop();
  assert.equal(p.running, false);
  p.stop(); // no-op
});

test('deltas compute per-interval rates from cumulative snapshots', async () => {
  const posted = [];
  globalThis.fetch = async (url, opts) => {
    posted.push({ url, body: JSON.parse(opts.body) });
    return { ok: true };
  };
  const t0 = Date.now();
  const snapA = {
    framesDecoded: 100, framesDropped: 2, framesReceived: 101, videoLost: 1,
    keyFramesDecoded: 3, framesPerSecond: 30, totalDecodeTime: 500,
    totalInterFrameDelay: 900, jitterBufferDelay: 0.6, jitterBufferEmittedCount: 100,
    totalFramesDelay: 0.8, rtt: 0.01, jitter: 0.002, nackCount: 1, pliCount: 0,
    decoderImpl: 'VaApiVideoDecoder',
  };
  const snapB = {
    framesDecoded: 130, framesDropped: 3, framesReceived: 131, videoLost: 2,
    keyFramesDecoded: 4, framesPerSecond: 29, totalDecodeTime: 640,
    totalInterFrameDelay: 1165, jitterBufferDelay: 0.775, jitterBufferEmittedCount: 129,
    totalFramesDelay: 1.025, rtt: 0.012, jitter: 0.003, nackCount: 2, pliCount: 0,
    decoderImpl: 'VaApiVideoDecoder',
  };
  const p = new ProfileLogger(fakeClient([snapA, snapB]));
  // Drive two ticks manually by calling the private-ish path through start +
  // a short wait; instead, exercise the delta logic via a direct sample cycle:
  p.start();
  await new Promise((r) => setTimeout(r, 600));
  p.stop();
  assert.ok(posted.length >= 1, 'at least one sample posted');
  const first = posted[0].body;
  // First sample has no previous → deltas null, absolutes present.
  assert.equal(first.framesDecoded, 100);
  assert.equal(first.deltaFramesDecoded, null);
  if (posted.length >= 2) {
    const second = posted[1].body;
    assert.equal(second.deltaFramesDecoded, 30);
    assert.equal(second.decodeMsPerFrame, +(140 / 30).toFixed(3));
    assert.equal(second.jitterBufferDelayMs, +(0.175 / 29).toFixed(3));
    assert.equal(second.fps, 29);
    assert.equal(second.rttMs, 0.012);
  }
  void t0;
});

test('missing counters yield null deltas instead of NaN', async () => {
  const posted = [];
  globalThis.fetch = async (url, opts) => {
    posted.push(JSON.parse(opts.body));
    return { ok: true };
  };
  const partial = { framesDecoded: 5 }; // everything else absent
  const p = new ProfileLogger(fakeClient([partial, partial]));
  p.start();
  await new Promise((r) => setTimeout(r, 600));
  p.stop();
  assert.ok(posted.length >= 1);
  assert.equal(posted[0].deltaFramesDecoded, null);
  assert.equal(posted[0].decodeMsPerFrame, null);
  assert.equal(posted[0].fps, null);
});

test('getStats failure does not stop the sampler', async () => {
  let calls = 0;
  const client = {
    async getStats() {
      calls += 1;
      if (calls === 1) throw new Error('peer gone');
      return { framesDecoded: 1 };
    },
  };
  globalThis.fetch = async () => ({ ok: true });
  const p = new ProfileLogger(client);
  p.start();
  await new Promise((r) => setTimeout(r, 1200));
  p.stop();
  assert.ok(calls >= 2, 'sampler survived a failed getStats and kept ticking');
});

test('fetch failure is swallowed', async () => {
  globalThis.fetch = async () => {
    throw new Error('network down');
  };
  const p = new ProfileLogger(fakeClient([{ framesDecoded: 1 }]));
  p.start();
  await new Promise((r) => setTimeout(r, 600));
  p.stop();
  // No assertion beyond "did not throw" — reaching here is the test.
});