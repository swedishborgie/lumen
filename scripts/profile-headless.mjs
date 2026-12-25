#!/usr/bin/env node
/**
 * profile-headless.mjs — drive headless Chromium against a running Lumen
 * server to collect performance traces autonomously.
 *
 * Uses the Chrome DevTools Protocol (CDP) over WebSocket (no puppeteer /
 * playwright dependency; only `ws`, already present in node_modules).
 *
 * Flow:
 *   1. Launch Chromium headless with --remote-debugging-port.
 *   2. Fetch the page's CDP WebSocket URL from /json.
 *   3. Inject `Authorization: Bearer <apiToken>` into every request via
 *      Network.setExtraHTTPHeaders so the OAuth2-protected server admits us.
 *   4. Navigate to https://host/?profile=1 (activates ProfileLogger).
 *   5. Wait for the WebRTC session to connect and run for `--duration` ms.
 *   6. Optionally drive motion by dispatching input events over the data
 *      channel (best-effort; media flows regardless).
 *   7. Report connection state + any console errors, then exit. The server
 *      side writes /tmp/lumen-profile/frames-*.jsonl and browser-*.jsonl.
 *
 * Usage:
 *   node scripts/profile-headless.mjs \
 *     --url https://localhost:8443 \
 *     --token ***"***"} \
 *     --duration 60000 \
 *     [--port 9222] [--ignore-tls]
 */
import { spawn } from 'node:child_process';
import { setTimeout as sleep } from 'node:timers/promises';
import WebSocket from 'ws';
import { readFileSync } from 'node:fs';

// ── Arg parsing ──────────────────────────────────────────────────────────────
function parseArgs(argv) {
  const args = { duration: 60000, port: 9222, ignoreTls: false, width: 1280, height: 720, fps: null };
  for (let i = 0; i < argv.length; i++) {
    switch (argv[i]) {
      case '--url': args.url = argv[++i]; break;
      case '--token': args.token = argv[++i]; break;
      case '--duration': args.duration = Number(argv[++i]); break;
      case '--port': args.port = Number(argv[++i]); break;
      case '--ignore-tls': args.ignoreTls = true; break;
      case '--fetch-auth': args.fetchAuth = true; break;
      case '--token-file': args.tokenFile = argv[++i]; break;
      case '--width': args.width = Number(argv[++i]); break;
      case '--height': args.height = Number(argv[++i]); break;
      case '--fps': args.fps = Number(argv[++i]); break;
      case '--no-profile': args.noProfile = true; break;
      case '--no-connect': args.noConnect = true; break;
      default: break;
    }
  }
  if (!args.url) throw new Error('--url is required');
  // --token-file reads the bearer token from a file (avoids passing the secret
  // on the command line / through environments that redact it).
  if (args.tokenFile) {
    args.token = readFileSync(args.tokenFile, 'utf8').trim();
  }
  return args;
}

// ── Minimal CDP client ───────────────────────────────────────────────────────
class Cdp {
  constructor(ws) {
    this.ws = ws;
    this.id = 0;
    this.pending = new Map();
    this.events = [];
    this.eventWaiters = [];
    ws.on('message', (raw) => {
      const msg = JSON.parse(raw.toString());
      if (msg.id !== undefined && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message));
        else resolve(msg.result);
      } else if (msg.method) {
        this.events.push(msg);
        for (let i = this.eventWaiters.length - 1; i >= 0; i--) {
          const w = this.eventWaiters[i];
          if (w.method === msg.method) {
            this.eventWaiters.splice(i, 1);
            w.resolve(msg.params);
          }
        }
      }
    });
  }

  send(method, params = {}) {
    const id = ++this.id;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
      setTimeout(() => {
        if (this.pending.has(id)) {
          this.pending.delete(id);
          reject(new Error(`CDP timeout: ${method}`));
        }
      }, 15000);
    });
  }

  waitEvent(method, timeoutMs = 30000) {
    // Return an already-buffered event if present.
    const existing = this.events.find((e) => e.method === method);
    if (existing) return Promise.resolve(existing.params);
    return new Promise((resolve, reject) => {
      const waiter = { method, resolve };
      this.eventWaiters.push(waiter);
      setTimeout(() => {
        const idx = this.eventWaiters.indexOf(waiter);
        if (idx >= 0) {
          this.eventWaiters.splice(idx, 1);
          reject(new Error(`timeout waiting for ${method}`));
        }
      }, timeoutMs);
    });
  }

  close() {
    try { this.ws.close(); } catch { /* ignore */ }
  }
}

async function fetchJson(url) {
  const res = await fetch(url, { signal: AbortSignal.timeout(5000) });
  if (!res.ok) throw new Error(`HTTP ${res.status} from ${url}`);
  return res.json();
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  const debugPort = args.port;
  // ?profile=1 activates the browser-side ProfileLogger (getStats every 500ms).
  // --no-profile omits it, to isolate whether stats POSTing interferes with the
  // signaling WebSocket during diagnosis.
  const targetUrl = args.noProfile ? args.url : `${args.url}/?profile=1`;

  console.log(`[rig] launching chromium headless on debug port ${debugPort}`);
  const chromeArgs = [
    '--headless=new',
    `--remote-debugging-port=${debugPort}`,
    '--no-sandbox',
    '--disable-gpu',
    '--disable-dev-shm-usage',
    '--no-first-run',
    '--no-default-browser-check',
    '--autoplay-policy=no-user-gesture-required',
    // WebRTC / media plumbing for a headless host.
    '--use-fake-ui-for-media-stream',
    '--use-fake-device-for-media-stream',
    '--enable-features=WebRTCPipeWireCapturer',
  ];
  if (args.ignoreTls) chromeArgs.push('--ignore-certificate-errors');
  // Optional Chrome netlog for diagnosing WebSocket/TLS teardowns at the network
  // layer (set LUMEN_RIG_NETLOG=/path/to/netlog.json). Captures every socket,
  // TLS session, and URL request so we can see exactly why the signaling WS dies.
  if (process.env.LUMEN_RIG_NETLOG) {
    chromeArgs.push(`--log-net-log=${process.env.LUMEN_RIG_NETLOG}`);
    chromeArgs.push('--net-log-capture-mode=IncludeSensitive');
    console.log('[rig] netlog capture enabled ->', process.env.LUMEN_RIG_NETLOG);
  }
  // NOTE: no positional URL argument — passing one makes headless Chromium
  // load it and then exit. We drive navigation entirely over CDP.

  const chrome = spawn('chromium', chromeArgs, {
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let chromeExited = false;
  chrome.on('exit', (code) => { chromeExited = true; console.log(`[rig] chromium exited code=${code}`); });
  chrome.stderr.on('data', () => { /* swallow verbose chromium logs */ });

  // Wait for the debugging endpoint to come up.
  let targets = null;
  for (let i = 0; i < 40; i++) {
    try {
      targets = await fetchJson(`http://127.0.0.1:${debugPort}/json`);
      if (Array.isArray(targets) && targets.length > 0) break;
    } catch { /* not up yet */ }
    await sleep(250);
  }
  if (!targets || targets.length === 0) {
    throw new Error(`chromium debug endpoint never came up on port ${debugPort}`);
  }

  // Prefer a real page target; fall back to the first target.
  const page = targets.find((t) => t.type === 'page') ?? targets[0];
  console.log(`[rig] attaching to target: ${page.type} ${page.url}`);

  const ws = new WebSocket(page.webSocketDebuggerUrl, {
    perMessageDeflate: false,
    headers: args.ignoreTls ? { 'ignore-certificate-errors': '1' } : undefined,
  });
  await new Promise((resolve, reject) => {
    ws.on('open', resolve);
    ws.on('error', reject);
  });

  const cdp = new Cdp(ws);
  const consoleErrors = [];
  const pageLoads = [];
  const allConsole = [];

  // Enable domains we care about.
  await cdp.send('Page.enable');
  await cdp.send('Runtime.enable');
  await cdp.send('Log.enable').catch(() => {});
  await cdp.send('Console.enable').catch(() => {});
  await cdp.send('Network.enable');

  // Inject the bearer token into every outgoing request so the OAuth2 server
  // admits headless requests without an interactive login.
  //
  // Two mechanisms are available:
  //   - default: Network.setExtraHTTPHeaders (simple, but observed to be
  //     ignored for the main-frame navigation in some Chromium builds).
  //   - --fetch-auth: Fetch request interception, rewriting the Authorization
  //     header on every request to the Lumen origin. More reliable for the
  //     initial document request; uses Fetch.continueRequest.
  const lumenOrigin = new URL(args.url).origin;
  if (args.token && args.fetchAuth) {
    await cdp.send('Fetch.enable', {
      patterns: [{ urlPattern: `${lumenOrigin}/*`, requestStage: 'Request' }],
    });
    console.log('[rig] Fetch interception enabled for', lumenOrigin);
  } else if (args.token) {
    await cdp.send('Network.setExtraHTTPHeaders', {
      headers: { Authorization: `Bearer ${args.token}` },
    });
    const tlen = args.token ? args.token.length : 0;
    console.log(`[rig] set Authorization bearer header (token length ${tlen})`);
  }

  // Capture console messages (the ProfileLogger debug-logs samples here) and,
  // in --fetch-auth mode, service Fetch.requestPaused by adding the header.
  // Wall-clock anchor for debug timing (ms since CDP attach). Used to prefix
  // network/WebSocket events so we can see exactly when the signaling socket
  // dies relative to ICE/PC state changes.
  const cdpT0 = Date.now();
  const ts = () => `+${((Date.now() - cdpT0) / 1000).toFixed(2)}s`;

  cdp.ws.on('message', (raw) => {
    void (async () => {
      try {
        const msg = JSON.parse(raw.toString());
        if (msg.method === 'Fetch.requestPaused' && args.token && args.fetchAuth) {
          const headers = { ...msg.params.request.headers, Authorization: `Bearer ${args.token}` };
          try {
            await cdp.send('Fetch.continueRequest', {
              requestId: msg.params.requestId,
              headers,
            });
          } catch (e) {
            console.log('[rig] continueRequest failed:', e.message);
            // Fall back to continuing without modification so we never hang.
            await cdp.send('Fetch.continueRequest', { requestId: msg.params.requestId }).catch(() => {});
          }
          return;
        }
        if (msg.method === 'Runtime.consoleAPICalled') {
          const text = (msg.params.args || [])
            .map((a) => a.value ?? a.description ?? '')
            .join(' ');
          allConsole.push(`[${msg.params.type}] ${text.slice(0, 200)}`);
          if (msg.params.type === 'error') consoleErrors.push(text);
          if (/profile|stats|sample/i.test(text)) pageLoads.push(text.slice(0, 160));
        }
        if (msg.method === 'Runtime.exceptionThrown') {
          const d = msg.params.exceptionDetails;
          allConsole.push(`[exception] ${d?.text ?? ''} ${d?.exception?.description ?? ''}`.slice(0, 250));
        }
        if (msg.method === 'Log.entryAdded') {
          allConsole.push(`[log:${msg.params.entry.level}] ${msg.params.entry.text.slice(0, 200)}`);
        }
        if (msg.method === 'Page.loadEventFired') {
          console.log('[rig] page load event fired');
        }
        if (process.env.LUMEN_RIG_DEBUG) {
          if (msg.method === 'Network.responseReceived') {
            console.log('[net]', msg.params.response.status, msg.params.response.mimeType, msg.params.response.url.slice(0, 60));
          }
          if (msg.method === 'Network.loadingFailed') {
            console.log('[net-fail]', msg.params.errorText, msg.params.type);
          }
          if (msg.method === 'Network.requestWillBeSent' && msg.params.request.url.includes('localhost:8443')) {
            const auth = msg.params.request.headers['Authorization'] || msg.params.request.headers['authorization'];
            console.log('[req]', msg.params.request.url.slice(0, 50), '| auth header:', auth ? auth.slice(0, 20) + '...' : 'MISSING');
          }
          if (msg.method === 'Network.webSocketCreated') {
            console.log(`${ts()} [ws-created]`, msg.params.url);
          }
          if (msg.method === 'Network.webSocketWillSendHandshakeRequest') {
            const hdrs = msg.params.request.headers || {};
            const auth = hdrs['Authorization'] || hdrs['authorization'];
            console.log('[ws-handshake] url=', msg.params.request.url, '| auth:', auth ? 'PRESENT' : 'MISSING');
          }
          if (msg.method === 'Network.webSocketHandshakeResponseReceived') {
            console.log(`${ts()} [ws-handshake-resp] status=`, msg.params.response.status);
          }
          if (msg.method === 'Network.webSocketClosed') {
            console.log(`${ts()} [ws-closed]`);
          }
          if (msg.method === 'Network.webSocketFrameError') {
            console.log(`${ts()} [ws-frame-error]`, msg.params.errorMessage);
          }
          if (msg.method === 'Network.webSocketFrameSent') {
            const p = msg.params.response.payloadData;
            console.log('[ws-sent]', typeof p === 'string' ? p.slice(0, 80) : '(binary)');
          }
          if (msg.method === 'Network.webSocketFrameReceived') {
            const p = msg.params.response.payloadData;
            console.log('[ws-recv]', typeof p === 'string' ? p.slice(0, 80) : '(binary)');
          }
        }
      } catch { /* ignore */ }
    })();
  });

  // Diagnostic (LUMEN_RIG_DEBUG only): instrument RTCPeerConnection ICE /
  // connection state transitions and selected candidate pairs into the console
  // so the rig can see WHY a session tears down. Profiling-only; no production
  // code is touched.
  if (process.env.LUMEN_RIG_DEBUG) {
    const probe = `
      (() => {
        const tag = '[ice-probe]';
        const t0 = performance.now();
        const bt = () => '+' + Math.round(performance.now() - t0) + 'ms';
        const OrigPC = window.RTCPeerConnection;
        window.RTCPeerConnection = function (...a) {
          const pc = new OrigPC(...a);
          const dump = (why) => {
            console.log(tag, bt(), why, 'ice=' + pc.iceConnectionState,
              'conn=' + pc.connectionState,
              'signaling=' + pc.signalingState);
            pc.getStats().then((stats) => {
              stats.forEach((r) => {
                if (r.type === 'transport' && r.selectedCandidatePairId) {
                  console.log(tag, 'selected-pair',
                    'local=' + (r.localCandidateId || ''),
                    'remote=' + (r.remoteCandidateId || ''));
                }
                if (r.type === 'candidate-pair' && r.selected) {
                  console.log(tag, 'pair', 'state=' + r.state,
                    'nw=' + r.nationality, 'local=' + r.localCandidateId,
                    'remote=' + r.remoteCandidateId);
                }
              });
            }).catch(() => {});
          };
          pc.addEventListener('iceconnectionstatechange', () => dump('ice-state'));
          pc.addEventListener('connectionstatechange', () => dump('conn-state'));
          return pc;
        };
        window.RTCPeerConnection.prototype = OrigPC.prototype;
        // Also capture WebSocket open/close/error codes directly, bypassing the
        // client logger's level filtering so we always see why signaling died.
        const OrigWS = window.WebSocket;
        window.WebSocket = function (...a) {
          const ws = new OrigWS(...a);
          console.log(tag, bt(), 'ws-open', a[0]);
          ws.addEventListener('close', (e) =>
            console.log(tag, bt(), 'ws-close', 'code=' + e.code, 'reason=' + (e.reason || ''), 'wasClean=' + e.wasClean));
          ws.addEventListener('error', () => console.log(tag, bt(), 'ws-error'));
          return ws;
        };
        window.WebSocket.prototype = OrigWS.prototype;
      })();`;
    await cdp.send('Page.addScriptToEvaluateOnNewDocument', { source: probe }).catch(() => {});
  }

  // Give headless Chrome a stable, realistic viewport so the client's
  // ResizeObserver sends one deterministic resize instead of churning over a
  // tiny default window. Overridable via --width/--height.
  await cdp.send('Emulation.setDeviceMetricsOverride', {
    width: args.width,
    height: args.height,
    deviceScaleFactor: 1,
    mobile: false,
  }).catch(() => {});

  // Optional live fps override: wrap WebSocket.prototype.send so that, once the
  // signaling socket is open, we inject a single {type:"request_settings",fps}
  // message. The server reinitializes the encoder at the new rate (and forces a
  // keyframe), letting us measure higher-fps behaviour without a service restart.
  if (args.fps) {
    const fpsInject = `
      (() => {
        const OrigWS = window.WebSocket;
        let injected = false;
        window.WebSocket = function (...a) {
          const ws = new OrigWS(...a);
          const origSend = ws.send.bind(ws);
          ws.send = (data) => {
            if (!injected && ws.readyState === 1) {
              injected = true;
              console.log('[fps-inject] requesting fps=${args.fps}');
              origSend(JSON.stringify({ type: 'request_settings', fps: ${args.fps} }));
            }
            return origSend(data);
          };
          return ws;
        };
        window.WebSocket.prototype = OrigWS.prototype;
      })();`;
    await cdp.send('Page.addScriptToEvaluateOnNewDocument', { source: fpsInject }).catch(() => {});
  }

  console.log(`[rig] navigating to ${targetUrl}`);
  await cdp.send('Page.navigate', { url: targetUrl });

  // Wait for the page's module scripts to initialize, then click Connect so the
  // WebRTC session is actually established (the client does not auto-connect).
  // The page auto-connects on load (web/index.html calls client.connect()), so
  // in the normal case WebRTC is already establishing by the time we get here.
  // Clicking the toggle unconditionally would hit the "already connected →
  // disconnect" branch of the button handler and tear down a healthy session,
  // which is what produced the mysterious ~2.5s WebSocket 1006 drops. Only click
  // Connect when the UI is actually idle; otherwise leave the auto-connect alone.
  await sleep(1500);
  if (args.noConnect) {
    console.log('[rig] --no-connect: skipping connect click');
  } else {
    try {
      const res = await cdp.send('Runtime.evaluate', {
        expression: `(() => {
          const btn = document.getElementById('btn-connect-toggle');
          if (!btn) return 'no-btn';
          const txt = (btn.textContent || '').trim();
          // Already connected/connecting: do NOT click (clicking would disconnect).
          if (txt === 'Disconnect' || txt.startsWith('Connecting')) {
            return 'already:' + txt;
          }
          if (btn.disabled) return 'disabled:' + txt;
          btn.click();
          return 'clicked';
        })()`,
        returnByValue: true,
      });
      console.log('[rig] connect button:', res.result?.value);
    } catch (e) {
      console.log('[rig] could not click connect:', e.message);
    }
  }

  // Give the page + WebRTC session time to connect and stream.
  const start = Date.now();
  let connected = false;
  while (Date.now() - start < args.duration) {
    await sleep(1000);
    // Probe connection state by reading the status element text (the client
    // updates #status via setStatus; it is not exposed on globalThis).
    try {
      const result = await cdp.send('Runtime.evaluate', {
        expression: `(() => {
          const statusEl = document.getElementById('status');
          const btn = document.getElementById('btn-connect-toggle');
          return JSON.stringify({
            status: statusEl ? statusEl.textContent.trim() : null,
            btnText: btn ? btn.textContent.trim() : null,
          });
        })()`,
        returnByValue: true,
      });
      const info = JSON.parse(result.result?.value ?? '{}');
      if (process.env.LUMEN_RIG_DEBUG) {
        console.log(`[state +${Math.round((Date.now()-start)/1000)}s] status=${JSON.stringify(info.status)} btn=${JSON.stringify(info.btnText)}`);
      }
      if (!connected && /connect|streaming|established/i.test(String(info.status)) && !/Connecting|failed|error/i.test(String(info.status))) {
        connected = true;
        console.log(`[rig] session connected at +${Math.round((Date.now()-start)/1000)}s (status=${info.status})`);
      }
    } catch { /* evaluate may fail mid-navigation */ }
  }

  const elapsed = Math.round((Date.now() - start) / 1000);
  console.log(`[rig] measurement window complete (${elapsed}s)`);
  console.log(`[rig] connected=${connected}`);

  // Diagnostics: where did the page end up, and is there a client?
  try {
    const diag = await cdp.send('Runtime.evaluate', {
      expression: `JSON.stringify({
        href: location.href,
        title: document.title,
        hasClient: !!(globalThis.lumenClient || globalThis.client),
        bodyState: document.body ? document.body.dataset.state : null,
      })`,
      returnByValue: true,
    });
    console.log('[rig] page diagnostics:', diag.result?.value);
  } catch (e) {
    console.log('[rig] diagnostics failed:', e.message);
  }
  if (consoleErrors.length > 0) {
    console.log(`[rig] page errors (${consoleErrors.length}):`);
    for (const e of consoleErrors.slice(0, 5)) console.log(`   ${e}`);
  }
  if (pageLoads.length > 0) {
    console.log(`[rig] profile-related console lines: ${pageLoads.length} (sample:`);
    for (const l of pageLoads.slice(0, 3)) console.log(`   ${l}`);
    console.log('   )');
  }
  if (process.env.LUMEN_RIG_DEBUG && allConsole.length > 0) {
    console.log(`[rig] all console output (${allConsole.length} lines):`);
    for (const l of allConsole.slice(0, 40)) console.log(`   ${l}`);
  }

  cdp.close();
  if (!chromeExited) chrome.kill('SIGTERM');
  await sleep(500);
  if (!chromeExited) chrome.kill('SIGKILL');
}

main().catch((err) => {
  console.error(`[rig] FATAL: ${err.message}`);
  process.exit(1);
});