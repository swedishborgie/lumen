/**
 * lumen-profile.mjs — Browser-side performance sampler.
 *
 * Samples `RTCPeerConnection.getStats()` at a fixed interval and POSTs each
 * snapshot to the server's `/api/profile/stats` endpoint, where it is joined
 * with the compositor's own frame trace by wall-clock time (both land in
 * /tmp/lumen-profile/*.jsonl when the server runs with LUMEN_PROFILE=1).
 *
 * Activation: `?profile=1` in the page URL, or toggling the perf overlay on
 * (the UI calls start()/stop() alongside the overlay). Samples are also
 * logged to the console at debug level so a headless run still produces
 * something greppable.
 *
 * Usage:
 *   const profiler = new ProfileLogger(client);
 *   profiler.start();   // on connect / overlay on
 *   profiler.stop();    // on disconnect / overlay off
 */

import { logger } from './lumen-debug.mjs';

const log = logger.forSubsystem('profile');

/** Sampling interval in ms. 500 ms balances resolution against getStats cost. */
const SAMPLE_INTERVAL_MS = 500;

/** Where samples are POSTed (relative to the page origin). */
const STATS_ENDPOINT = '/api/profile/stats';

export class ProfileLogger {
  #client;
  #timer = null;
  #prev = null; // previous snapshot, for delta computation
  #samples = 0;
  /** When true, snapshots are console-logged in addition to being posted. */
  #verbose = false;

  /**
   * @param {{ getStats: () => Promise<object|null>, state?: string }} client
   *   A LumenClient (or anything exposing getStats()).
   * @param {{ verbose?: boolean }} [opts]
   */
  constructor(client, opts = {}) {
    this.#client = client;
    this.#verbose = Boolean(opts.verbose);
  }

  /** Number of samples taken since start() (reset by stop()). */
  get sampleCount() {
    return this.#samples;
  }

  /** Begin sampling. Idempotent — calling start() twice is a no-op. */
  start() {
    if (this.#timer !== null) return;
    this.#prev = null;
    this.#samples = 0;
    this.#timer = setInterval(() => this.#tick(), SAMPLE_INTERVAL_MS);
    log.debug('start', `Profile sampling started (${SAMPLE_INTERVAL_MS} ms)`);
  }

  /** Stop sampling. Idempotent. */
  stop() {
    if (this.#timer === null) return;
    clearInterval(this.#timer);
    this.#timer = null;
    log.debug('stop', `Profile sampling stopped after ${this.#samples} samples`);
  }

  /** True while sampling is active. */
  get running() {
    return this.#timer !== null;
  }

  async #tick() {
    let snap;
    try {
      snap = await this.#client.getStats();
    } catch (e) {
      // A failed getStats() mid-session (peer gone) should not kill the timer.
      log.debug('tick', `getStats failed: ${e?.message ?? e}`);
      return;
    }
    if (!snap) return; // not connected yet
    this.#samples += 1;

    const payload = {
      t: Date.now(),
      ...this.#deltas(snap, this.#prev),
    };
    this.#prev = snap;

    if (this.#verbose) {
      // Compact one-line console record for headless/CLI runs.
      log.debug(
        'sample',
        JSON.stringify({
          fps: payload.fps,
          decodeMs: payload.decodeMsPerFrame,
          jitterBufMs: payload.jitterBufferDelayMs,
          lost: payload.packetsLost,
          keyframes: payload.keyFramesDecoded,
        }),
      );
    }

    this.#post(payload);
  }

  /**
   * Compute per-interval deltas from two cumulative snapshots. Pure function
   * exported for tests; returns null fields when the browser didn't expose a
   * counter.
   * @param {object} curr current snapshot
   * @param {object|null} prev previous snapshot (null on first sample)
   * @returns {object} delta payload
   */
  #deltas(curr, prev) {
    const d = (key) => {
      if (!prev || curr[key] == null || prev[key] == null) return null;
      return Math.max(0, curr[key] - prev[key]);
    };
    const perFrame = (totalKey, countKey) => {
      const tot = d(totalKey);
      const cnt = d(countKey);
      if (tot == null || cnt == null || cnt === 0) return null;
      return +(tot / cnt).toFixed(3);
    };
    return {
      // Cumulative counters (absolute values, useful for rate computation offline)
      framesDecoded: curr.framesDecoded ?? null,
      framesDropped: curr.framesDropped ?? null,
      framesReceived: curr.framesReceived ?? null,
      packetsLost: curr.videoLost ?? null,
      keyFramesDecoded: curr.keyFramesDecoded ?? null,
      // Per-interval deltas
      deltaFramesDecoded: d('framesDecoded'),
      deltaFramesDropped: d('framesDropped'),
      deltaPacketsLost: d('videoLost'),
      deltaKeyFrames: d('keyFramesDecoded'),
      // Rates / averages (ms or count per second over the interval)
      fps: curr.framesPerSecond ?? null,
      decodeMsPerFrame: perFrame('totalDecodeTime', 'framesDecoded'),
      interFrameDelayMs: perFrame('totalInterFrameDelay', 'framesReceived'),
      jitterBufferDelayMs: perFrame('jitterBufferDelay', 'jitterBufferEmittedCount'),
      frameDelayMs: perFrame('totalFramesDelay', 'framesDecoded'),
      rttMs: curr.rtt ?? null,
      jitter: curr.jitter ?? null,
      nackCount: curr.nackCount ?? null,
      pliCount: curr.pliCount ?? null,
      decoderImpl: curr.decoderImpl ?? null,
    };
  }

  async #post(payload) {
    try {
      await fetch(STATS_ENDPOINT, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(payload),
        // Profiling samples are fire-and-forget; don't block the next tick.
        keepalive: true,
      });
    } catch {
      // Server unreachable (e.g. profiling without a backend) — ignore.
    }
  }
}

/** True when the page URL carries ?profile=1 (or &profile=1). */
export function profileRequested(search = globalThis.location?.search ?? '') {
  return new URLSearchParams(search).get('profile') === '1';
}