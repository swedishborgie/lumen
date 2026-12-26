#!/usr/bin/env node
/**
 * ws-fallback-probe.mjs — drive headless Chromium against a running Lumen
 * server with WebRTC disabled, forcing the WebSocket fallback transport.
 *
 * Verifies end-to-end that:
 *   1. The client detects ICE failure (or is forced past it).
 *   2. ws_transport negotiation over /ws/signal succeeds.
 *   3. The binary media socket at /ws/stream/{id} delivers decodable frames.
 *   4. The canvas renderer receives decoded VideoFrames.
 *
 * Usage:
 *   node scripts/ws-fallback-probe.mjs --url http://127.0.0.1:8090 [--port 9334]
 *
 * Pass --ws-only when the server runs with --ws-default (transports =
 * ["websocket"]): the client skips RTCPeerConnection entirely, so no
 * connectionState patching is needed.
 */
import { spawn } from 'node:child_process';
import { setTimeout as sleep } from 'node:timers/promises';
import WebSocket from 'ws';

function parseArgs(argv) {
  const args = { port: 9334, duration: 20000, wsOnly: false };
  for (let i = 0; i < argv.length; i++) {
    switch (argv[i]) {
      case '--url': args.url = argv[++i]; break;
      case '--port': args.port = Number(argv[++i]); break;
      case '--duration': args.duration = Number(argv[++i]); break;
      case '--ws-only': args.wsOnly = true; break;
      default: break;
    }
  }
  if (!args.url) throw new Error('--url is required');
  return args;
}

class Cdp {
  constructor(ws) {
    this.ws = ws; this.id = 0; this.pending = new Map();
    ws.on('message', (raw) => {
      const msg = JSON.parse(raw.toString());
      if (msg.id !== undefined && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message)); else resolve(msg.result);
      }
    });
  }
  send(method, params = {}) {
    const id = ++this.id;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
      setTimeout(() => {
        if (this.pending.has(id)) { this.pending.delete(id); reject(new Error(`CDP timeout: ${method}`)); }
      }, 15000);
    });
  }
  close() { try { this.ws.close(); } catch { /* ignore */ } }
}

async function fetchJson(url) {
  const res = await fetch(url, { signal: AbortSignal.timeout(5000) });
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
  return res.json();
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  console.log(`[probe] launching chromium headless on port ${args.port}`);
  const chrome = spawn('chromium', [
    '--headless=new',
    `--remote-debugging-port=${args.port}`,
    '--no-sandbox', '--disable-gpu', '--disable-dev-shm-usage',
    '--no-first-run', '--no-default-browser-check',
    '--autoplay-policy=no-user-gesture-required',
  ], { stdio: ['ignore', 'pipe', 'pipe'] });
  let chromeExited = false;
  chrome.on('exit', () => { chromeExited = true; });
  chrome.stderr.on('data', () => {});

  let targets = null;
  for (let i = 0; i < 40; i++) {
    try {
      targets = await fetchJson(`http://127.0.0.1:${args.port}/json`);
      if (targets?.length) break;
    } catch { /* not up */ }
    await sleep(250);
  }
  if (!targets?.length) throw new Error('chromium debug endpoint never came up');
  const page = targets.find((t) => t.type === 'page') ?? targets[0];

  const ws = new WebSocket(page.webSocketDebuggerUrl, { perMessageDeflate: false });
  await new Promise((resolve, reject) => { ws.on('open', resolve); ws.on('error', reject); });
  const cdp = new Cdp(ws);
  const consoleLines = [];
  ws.on('message', (raw) => {
    const msg = JSON.parse(raw.toString());
    if (msg.method === 'Runtime.consoleAPICalled') {
      const text = msg.params.args?.map((a) => a.value ?? a.description ?? '').join(' ') ?? '';
      consoleLines.push(text);
    }
  });

  await cdp.send('Page.enable');
  await cdp.send('Runtime.enable');

  if (!args.wsOnly) {
    // Force ICE to fail instantly: replace RTCPeerConnection with a stub whose
    // connectionState goes straight to 'failed'. The client's fallback logic
    // then takes over without waiting for real ICE timeouts.
    const forceFail = `(() => {
      const OrigPC = window.RTCPeerConnection;
      window.RTCPeerConnection = function(...a) {
        const pc = new OrigPC(...a);
        // After construction, immediately report failure.
        setTimeout(() => {
          Object.defineProperty(pc, 'connectionState', { get: () => 'failed' });
          pc.onconnectionstatechange?.({ target: pc });
        }, 100);
        return pc;
      };
      window.RTCPeerConnection.prototype = OrigPC.prototype;
      return 'patched';
    })()`;
    await cdp.send('Page.addScriptToEvaluateOnNewDocument', { source: forceFail });
  } else {
    console.log('[probe] ws-only mode: server advertises websocket-only; no RTCPeerConnection patch');
  }

  console.log(`[probe] navigating to ${args.url}`);
  await cdp.send('Page.navigate', { url: args.url });
  await sleep(2000);

  // The page auto-connects; with the patched PC it should fall back to WS.
  // Note: WebRTC may connect first (the patch fires 'failed' ~100ms after PC
  // construction), so wait for the status text to switch to the fallback
  // label rather than assuming the first 'connected' is the fallback one.
  let fallbackActive = false;
  const start = Date.now();
  while (Date.now() - start < args.duration) {
    await sleep(500);
    try {
      const res = await cdp.send('Runtime.evaluate', {
        expression: `(() => {
          const status = document.getElementById('status')?.textContent ?? '';
          const canvas = document.getElementById('video-canvas');
          return JSON.stringify({ status, hasCanvas: !!canvas });
        })()`,
        returnByValue: true,
      });
      const info = JSON.parse(res.result?.value ?? '{}');
      if (/WebSocket fallback/i.test(info.status)) {
        fallbackActive = true;
        console.log(`[probe] fallback active at +${Math.round((Date.now()-start)/1000)}s (status=${info.status}, canvas=${info.hasCanvas})`);
        break;
      }
    } catch { /* nav in flight */ }
  }

  // Give the media pipeline a moment, then check for decoded frames on canvas
  // and audio pipeline health.
  await sleep(4000);
  let canvasPixels = 0;
  try {
    const res = await cdp.send('Runtime.evaluate', {
      expression: `(() => {
        const c = document.getElementById('video-canvas');
        if (!c || !c.width) return 'no-canvas';
        const ctx = c.getContext('2d');
        if (!ctx) return 'no-ctx';
        const d = ctx.getImageData(0, 0, Math.min(c.width, 64), Math.min(c.height, 64)).data;
        let nonZero = 0;
        for (let i = 0; i < d.length; i += 4) if (d[i] || d[i+1] || d[i+2]) nonZero++;
        return JSON.stringify({ w: c.width, h: c.height, nonZero, total: d.length / 4 });
      })()`,
      returnByValue: true,
    });
    const pix = JSON.parse(res.result?.value ?? '{}');
    canvasPixels = pix.nonZero ?? 0;
    console.log(`[probe] canvas: ${res.result?.value}`);
  } catch (e) {
    console.log('[probe] canvas check failed:', e.message);
  }

  // Audio health: count running AudioContexts and any decoder errors logged.
  try {
    const res = await cdp.send('Runtime.evaluate', {
      expression: `(() => {
        // We cannot reach module-scoped state; instead check for audio-related
        // console warnings captured below and report AudioContext support.
        return JSON.stringify({
          audioCtxSupported: typeof AudioContext !== 'undefined',
          audioDecoderSupported: typeof AudioDecoder !== 'undefined',
        });
      })()`,
      returnByValue: true,
    });
    console.log(`[probe] audio support: ${res.result?.value}`);
  } catch (e) {
    console.log('[probe] audio check failed:', e.message);
  }

  const fallbackLines = consoleLines.filter((l) => /ws-fallback|fallback|VideoDecoder/i.test(l));
  console.log(`[probe] RESULT fallback=${fallbackActive} canvasPixels=${canvasPixels}`);
  if (fallbackLines.length) {
    console.log('[probe] relevant console:');
    for (const l of fallbackLines.slice(0, 8)) console.log('   ', l.slice(0, 160));
  }
  const errors = consoleLines.filter((l) => /error|fail/i.test(l) && !/ICE failed|fallback/i.test(l));
  if (errors.length) {
    console.log(`[probe] console errors (${errors.length}):`);
    for (const l of errors.slice(0, 5)) console.log('   ', l.slice(0, 160));
  }

  cdp.close();
  if (!chromeExited) chrome.kill('SIGTERM');
  await sleep(500);
  if (!chromeExited) chrome.kill('SIGKILL');
  process.exit(fallbackActive && canvasPixels > 0 ? 0 : 1);
}

main().catch((err) => { console.error('[probe] FATAL:', err.message); process.exit(1); });
