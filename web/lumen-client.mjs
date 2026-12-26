/**
 * lumen-client.mjs — WebRTC connection library for Lumen.
 *
 * Manages signaling, ICE, media tracks, and the input data channel.
 * Framework-agnostic; communicates via CustomEvents on EventTarget.
 *
 * Events dispatched:
 *   statuschange  — { detail: string }
 *   statechange   — { detail: 'idle'|'connecting'|'connected'|'disconnected' }
 *   track         — { detail: MediaStreamTrack }
 */

/** Validate server-provided ICE settings without an implicit public STUN fallback. */
export function peerConnectionConfig(cfg) {
  if (!cfg || !Array.isArray(cfg.iceServers)) {
    throw new Error('Server returned invalid ICE configuration');
  }
  const policy = cfg.iceTransportPolicy ?? 'all';
  if (policy !== 'all' && policy !== 'relay') {
    throw new Error('Server returned invalid ICE transport policy');
  }
  if (policy === 'relay' && !cfg.iceServers.some(server => {
    const urls = Array.isArray(server.urls) ? server.urls : [server.urls];
    return urls.some(url => typeof url === 'string' && /^turns?:/.test(url));
  })) {
    throw new Error('Relay-only mode requires a TURN server');
  }
  return { iceServers: cfg.iceServers, iceTransportPolicy: policy, bundlePolicy: 'max-bundle' };
}

// Maps DOM KeyboardEvent.code (physical key, locale-independent) →
// Linux evdev scancode (KEY_* values from linux/input-event-codes.h).
// The compositor adds +8 to convert to XKB keycodes.  Scancodes must stay in
// 1..255: the compositor stores them as u32 but XKB keycodes are u8-sized in
// practice, and out-of-range values silently misfire.
export const KEY_MAP = {
  // Escape / top row
  Escape:1,Backquote:41,Digit1:2,Digit2:3,Digit3:4,Digit4:5,Digit5:6,
  Digit6:7,Digit7:8,Digit8:9,Digit9:10,Digit0:11,Minus:12,Equal:13,
  Backspace:14,
  // Top letter row
  Tab:15,KeyQ:16,KeyW:17,KeyE:18,KeyR:19,KeyT:20,KeyY:21,
  KeyU:22,KeyI:23,KeyO:24,KeyP:25,BracketLeft:26,BracketRight:27,
  // Home row
  Enter:28,ControlLeft:29,KeyA:30,KeyS:31,KeyD:32,KeyF:33,KeyG:34,
  KeyH:35,KeyJ:36,KeyK:37,KeyL:38,Semicolon:39,Quote:40,
  // Bottom row
  ShiftLeft:42,Backslash:43,KeyZ:44,KeyX:45,KeyC:46,KeyV:47,KeyB:48,
  KeyN:49,KeyM:50,Comma:51,Period:52,Slash:53,ShiftRight:54,
  // Modifiers / space
  NumpadMultiply:55,AltLeft:56,Space:57,CapsLock:58,
  // F1–F12
  F1:59,F2:60,F3:61,F4:62,F5:63,F6:64,F7:65,F8:66,
  F9:67,F10:68,NumLock:69,ScrollLock:70,
  // F11, F12 (evdev positions differ from Fx sequence)
  IntlBackslash:86,F11:87,F12:88,
  // F13–F24
  F13:183,F14:184,F15:185,F16:186,F17:187,F18:188,
  F19:189,F20:190,F21:191,F22:192,F23:193,F24:194,
  // Numpad
  Numpad7:71,Numpad8:72,Numpad9:73,NumpadSubtract:74,
  Numpad4:75,Numpad5:76,Numpad6:77,NumpadAdd:78,
  Numpad1:79,Numpad2:80,Numpad3:81,Numpad0:82,NumpadDecimal:83,
  NumpadEnter:96,NumpadDivide:98,
  NumpadEqual:117,NumpadComma:121,
  NumpadParenLeft:179,NumpadParenRight:180,
  // Navigation cluster
  PrintScreen:99,Pause:119,
  Insert:110,Delete:111,Home:102,End:107,PageUp:104,PageDown:109,
  ArrowUp:103,ArrowLeft:105,ArrowRight:106,ArrowDown:108,
  // Extended modifiers / meta
  ControlRight:97,AltRight:100,MetaLeft:125,MetaRight:126,ContextMenu:127,
  // International / IME (Japanese, Korean)
  IntlRo:89,IntlYen:124,
  KanaMode:93,Convert:92,NonConvert:94,
  Lang1:122,Lang2:123,
  // Audio / volume
  AudioVolumeMute:113,AudioVolumeDown:114,AudioVolumeUp:115,
  // Media transport
  MediaPlayPause:164,MediaStop:166,
  MediaTrackNext:163,MediaTrackPrevious:165,MediaSelect:226,
  // Browser navigation
  BrowserBack:158,BrowserForward:159,BrowserRefresh:173,BrowserStop:128,
  BrowserSearch:217,BrowserFavorites:156,BrowserHome:172,
  // Launch shortcuts
  LaunchMail:155,LaunchApp1:148,LaunchApp2:149,
  // System
  Eject:161,Sleep:142,WakeUp:143,Power:116,
};

import { logger } from './lumen-debug.mjs';
import { WsMediaTransport, webcodecsConfig, FRAME_VIDEO_KEY, FRAME_AUDIO_OPUS } from './ws-media-transport.mjs';
const log = logger.forSubsystem('client');

// Indexed by e.button: 0=left, 1=middle, 2=right, 3=back, 4=forward
// Linux evdev:       BTN_LEFT=272, BTN_MIDDLE=274, BTN_RIGHT=273,
//                    BTN_SIDE=275, BTN_EXTRA=276
export const BTN_CODES = [272, 274, 273, 275, 276];

/**
 * Reduce a list of RTCStatsReport entries (or any iterable of stat-record
 * objects with `type`/`kind` fields) into the structured snapshot used by the
 * performance monitor and metrics copy button.
 *
 * Extracted from LumenClient.getStats() so the reduction can be unit-tested
 * with fixture report data — no peer connection required.
 *
 * @param {{ forEach: (cb: (r: object) => void) => void } | Iterable<object>} reports
 *   Stats reports; anything with a forEach works (RTCStatsReport), or pass an array.
 * @returns {object} snapshot — see field list below; null-valued fields mean the
 *   browser did not expose that statistic.
 */
export function summarizeStats(reports) {
  const snap = {
    videoBytes: 0, videoPackets: 0, videoLost: 0,
    framesDecoded: 0, framesDropped: 0, framesReceived: 0,
    jitter: null, rtt: null, decoderImpl: null,
    // Extended fields (may be null in browsers that don't expose them)
    nackCount: null, pliCount: null,
    totalDecodeTime: null, totalInterFrameDelay: null,
    framesPerSecond: null, keyFramesDecoded: null,
    // Jitter-buffer / end-to-end pipeline fields (Chromium exposes these;
    // Firefox does not — they stay null there).
    jitterBufferDelay: null, jitterBufferEmittedCount: null,
    totalFramesDelay: null, sumOfSquaredFrameDelay: null,
    frameDuration: null, totalAssemblyTime: null,
    totalDecodeTimeWithOutFrags: null, qpSum: null,
  };
  const visit = (r) => {
    if (r.type === 'inbound-rtp' && r.kind === 'video') {
      snap.videoBytes            = r.bytesReceived           ?? 0;
      snap.videoPackets          = r.packetsReceived         ?? 0;
      snap.videoLost             = r.packetsLost             ?? 0;
      snap.framesDecoded         = r.framesDecoded           ?? 0;
      snap.framesDropped         = r.framesDropped           ?? 0;
      snap.framesReceived        = r.framesReceived          ?? 0;
      snap.jitter                = r.jitter                  ?? null;
      snap.decoderImpl           = r.decoderImplementation   ?? null;
      snap.nackCount             = r.nackCount               ?? null;
      snap.pliCount              = r.pliCount                ?? null;
      snap.totalDecodeTime       = r.totalDecodeTime         ?? null;
      snap.totalInterFrameDelay  = r.totalInterFrameDelay    ?? null;
      snap.framesPerSecond       = r.framesPerSecond         ?? null;
      snap.keyFramesDecoded      = r.keyFramesDecoded        ?? null;
      snap.jitterBufferDelay     = r.jitterBufferDelay       ?? null;
      snap.jitterBufferEmittedCount = r.jitterBufferEmittedCount ?? null;
      snap.totalFramesDelay      = r.totalFramesDelay        ?? null;
      snap.sumOfSquaredFrameDelay = r.sumOfSquaredFrameDelay ?? null;
      snap.frameDuration         = r.frameDuration           ?? null;
      snap.totalAssemblyTime     = r.totalAssemblyTime       ?? null;
      snap.totalDecodeTimeWithOutFrags = r.totalDecodeTimeWithOutFrags ?? null;
      snap.qpSum                 = r.qpSum                   ?? null;
    }
    if (r.type === 'remote-inbound-rtp' && r.kind === 'video') {
      snap.rtt = r.roundTripTime ?? null;
    }
  };
  if (typeof reports?.forEach === 'function') {
    reports.forEach(visit);
  } else {
    for (const r of reports ?? []) visit(r);
  }
  return snap;
}

/**
 * Maps Lumen codec names to WebRTC MIME types for setCodecPreferences().
 * Exported for tests; used internally when applying the preferred-codec option.
 * @param {string} [codec]
 * @returns {string|null} MIME type, or null for unknown/undefined codecs.
 */
export function codecNameToMime(codec) {
  switch (codec?.toLowerCase()) {
    case 'h264': return 'video/H264';
    case 'h265': return 'video/H265';
    case 'vp9':  return 'video/VP9';
    case 'av1':  return 'video/AV1';
    default:     return null;
  }
}

export class LumenClient extends EventTarget {
  #pc          = null;
  #ws          = null;
  #dc          = null;
  #stream      = null;
  #sessionId   = null;
  #state       = 'idle';
  #onmetrics   = null;  // callback(metricsPayload) invoked when server pushes metrics
  #capabilities = null; // capabilities from /api/config
  #spacesEnabled = false;
  // WebSocket fallback transport (active only when ICE failed).
  #wsTransport = null;
  /** Timestamp (ms) of the last throttled keyframe request on the WS socket. */
  #wsLastKeyframeRequestMs = 0;
  #videoDecoder = null;
  #audioCtx = null;
  #useWsTransport = false;

  get stream()        { return this.#stream; }
  get state()         { return this.#state; }
  get sessionId()     { return this.#sessionId; }
  get dcReadyState()  { return this.#dc?.readyState ?? 'null'; }
  /** True when the WebSocket fallback transport is active. */
  get usingWsTransport() { return this.#useWsTransport; }
  /** True when the WS-fallback AudioContext exists and is currently running
   *  (i.e. audio output actually plays). False while suspended or absent. */
  get wsAudioRunning() { return this.#audioCtx?.state === 'running'; }
  /** @returns {{ codecs: string[], currentCodec: string, fps: number }|null} */
  get capabilities()  { return this.#capabilities; }
  get spacesEnabled() { return this.#spacesEnabled; }

  /**
   * Connect to the Lumen server.
   * @param {string} [signalUrl] - WebSocket URL; defaults to current host.
   * @param {{ codec?: string, fps?: number }} [options] - Preferred stream settings.
   */
  async connect(signalUrl, options = {}) {
    if (this.#state !== 'idle') return;
    this.#setState('connecting');
    this.#setStatus('Opening signaling channel\u2026');

    const url = signalUrl ?? `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/ws/signal`;

    log.info('websocket', 'Opening WebSocket:', url);
    this.#ws = new WebSocket(url);

    // Persistent handlers active for the lifetime of this connection.
    this.#ws.onerror = () => {
      log.error('websocket', 'WebSocket error');
      this.#setStatus('WebSocket error');
      this.disconnect();
    };
    this.#ws.onclose = (e) => {
      log.warn('websocket', `WebSocket closed (code: ${e.code}, reason: ${e.reason || 'none'})`);
      this.#setStatus('Signaling closed');
      this.disconnect();
    };

    // Wait for the WebSocket to open. Use once-listeners so we don't overwrite
    // the persistent onerror handler above.
    const wsOpened = await new Promise((resolve) => {
      this.#ws.addEventListener('open',  () => resolve(true),  { once: true });
      this.#ws.addEventListener('error', () => resolve(false), { once: true });
    });
    if (!wsOpened) return; // Failed to open; onerror/onclose will call disconnect().
    log.info('websocket', 'WebSocket opened');

    // Fetch ICE server configuration from the server (includes TURN credentials
    // when the embedded TURN server is enabled).
    this.#setStatus('Fetching ICE configuration\u2026');
    let rtcConfig;
    // Raw /api/config payload; needed after the try block (e.g. transports).
    let serverConfig = null;
    log.debug('ice-config', 'Fetching ICE server config from /api/config');
    try {
      const response = await fetch('/api/config');
      if (!response.ok) throw new Error(`ICE configuration request failed (${response.status})`);
      const cfg = await response.json();
      serverConfig = cfg;
      rtcConfig = peerConnectionConfig(cfg);
      this.#spacesEnabled = cfg.spaces === true;
      log.info('ice-config', `Using ${rtcConfig.iceServers.length} ICE server(s), policy ${rtcConfig.iceTransportPolicy}`);
      if (cfg.hostname) {
        document.title = `${cfg.hostname} - Lumen`;
      }
      if (cfg.capabilities) {
        this.#capabilities = cfg.capabilities;
        log.info('ice-config', 'Server capabilities:', cfg.capabilities);
        this.dispatchEvent(new CustomEvent('capabilitieschanged', { detail: cfg.capabilities }));
      }
    } catch (e) {
      log.error('ice-config', 'Could not load ICE configuration:', e);
      this.disconnect();
      this.#setStatus(`Connection failed: ${e.message}`);
      return;
    }

    // Install the signaling message handler for BOTH transport paths. It must
    // be wired before either branch diverges: the ws-only path returns early
    // (below) and would otherwise never receive settings_applied / error /
    // metrics / spaces messages.
    this.#ws.onmessage = (evt) => this.#handleSignalMessage(evt);

    // WebSocket-only server (--ws-default): skip RTCPeerConnection entirely
    // and go straight to the fallback transport.
    if (Array.isArray(serverConfig?.transports) && !serverConfig.transports.includes('webrtc')) {
      log.info('ice-config', 'Server advertises websocket-only transports; skipping WebRTC');
      await this.#startWsFallback();
      return;
    }

    this.#setStatus('Setting up peer connection\u2026');
    log.info('peer-connection', `Creating RTCPeerConnection (policy: ${rtcConfig.iceTransportPolicy})`);
    this.#pc = new RTCPeerConnection(rtcConfig);

    this.#stream = new MediaStream();

    this.#pc.ontrack = (e) => {
      log.debug('peer-connection', `Track received: kind=${e.track.kind} id=${e.track.id}`);
      this.#stream.addTrack(e.track);
      this.dispatchEvent(new CustomEvent('track', { detail: e.track }));
    };

    this.#pc.onicecandidate = (e) => {
      if (!e.candidate) {
        log.debug('ice', 'ICE gathering complete (null candidate)');
        return;
      }
      log.debug('ice', `ICE candidate gathered: ${e.candidate.type ?? 'unknown'} ${e.candidate.protocol ?? ''}`);
      log.verbose('ice', 'Candidate string:', e.candidate.candidate);
      if (this.#ws?.readyState === WebSocket.OPEN) {
        log.debug('ice', 'Sending ICE candidate to server');
        this.#ws.send(JSON.stringify({
          type: 'candidate',
          candidate: e.candidate.candidate,
          sdp_mid: e.candidate.sdpMid,
          sdp_m_line_index: e.candidate.sdpMLineIndex,
        }));
      } else {
        log.warn('ice', 'WebSocket not open — dropping outbound ICE candidate');
      }
    };

    this.#pc.onicegatheringstatechange = () => {
      log.debug('peer-connection', `ICE gathering state: ${this.#pc.iceGatheringState}`);
    };

    this.#pc.oniceconnectionstatechange = () => {
      const s = this.#pc.iceConnectionState;
      const lvl = s === 'failed' ? 'error' : (s === 'disconnected' || s === 'closed') ? 'warn' : 'info';
      log[lvl]('peer-connection', `ICE connection state: ${s}`);
    };

    this.#pc.onconnectionstatechange = () => {
      const s = this.#pc.connectionState;
      const lvl = s === 'failed' ? 'error' : (s === 'disconnected' || s === 'closed') ? 'warn' : 'info';
      log[lvl]('peer-connection', `Connection state: ${s}`);
      if (s === 'connecting') {
        this.#setStatus('Establishing ICE connection\u2026');
      } else if (s === 'failed') {
        // ICE failed: try the WebSocket fallback before giving up.
        log.info('transport', 'ICE failed — selecting WebSocket fallback transport');
        this.#setStatus('ICE failed \u2014 trying WebSocket fallback\u2026');
        this.#startWsFallback().catch((e) => {
          log.error('ws-fallback', 'Fallback failed:', e);
          this.disconnect();
        });
        return;
      } else if (s === 'disconnected') {
        this.#setStatus('Connection interrupted\u2026');
      }
      // 'connected' → data channel open sets 'Connected'
      // 'closed'    → disconnect() sets 'Idle'
      if (['failed', 'closed', 'disconnected'].includes(s) && !this.#useWsTransport) {
        this.disconnect();
      }
    };

    log.debug('transceiver', 'Adding video transceiver (recvonly)');
    const videoTransceiver = this.#pc.addTransceiver('video', { direction: 'recvonly' });
    log.debug('transceiver', 'Adding audio transceiver (recvonly)');
    this.#pc.addTransceiver('audio', { direction: 'recvonly' });

    // Apply codec preference if requested and the browser API is available.
    const preferredCodec = options.codec ?? this.#capabilities?.currentCodec;
    if (preferredCodec && videoTransceiver.setCodecPreferences) {
      try {
        const allCodecs = RTCRtpReceiver.getCapabilities('video')?.codecs ?? [];
        const mimeTarget = codecNameToMime(preferredCodec);
        if (mimeTarget) {
          const preferred = allCodecs.filter(c => c.mimeType.toLowerCase() === mimeTarget.toLowerCase());
          const rest = allCodecs.filter(c => c.mimeType.toLowerCase() !== mimeTarget.toLowerCase());
          if (preferred.length > 0) {
            videoTransceiver.setCodecPreferences([...preferred, ...rest]);
            log.info('transceiver', `Codec preference set to ${preferredCodec}`);
          } else {
            log.warn('transceiver', `Preferred codec ${preferredCodec} not supported by browser; using browser default`);
          }
        }
      } catch (e) {
        log.warn('transceiver', 'setCodecPreferences failed:', e);
      }
    }

    log.debug('data-channel', "Creating data channel 'input'");
    this.#dc = this.#pc.createDataChannel('input');
    this.#dc.onopen  = () => {
      log.info('transport', 'WebRTC connected — data channel open, using WebRTC transport');
      log.info('data-channel', 'Data channel opened — connection established');
      this.#setState('connected');
      this.#setStatus('Connected');
    };
    this.#dc.onclose = () => {
      log.warn('data-channel', 'Data channel closed');
      this.#dc = null;
    };
    this.#dc.onerror = (e) => {
      log.error('data-channel', 'Data channel error:', e);
      console.error('[lumen-client] data channel error', e);
    };
    this.#dc.onmessage = (e) => {
      try {
        const msg = JSON.parse(e.data);
        this.dispatchEvent(new CustomEvent('dcmessage', { detail: msg }));
      } catch (err) {
        log.warn('data-channel', 'Failed to parse data channel message:', err);
        console.warn('[lumen-client] data channel message parse error', err);
      }
    };

    log.debug('offer', 'Creating SDP offer');
    const offer = await this.#pc.createOffer();
    log.debug('offer', 'Setting local description');
    await this.#pc.setLocalDescription(offer);
    log.verbose('offer', 'Local SDP:\n' + offer.sdp);

    // Send settings request before the offer if the client has a preference
    // that differs from the current server settings.
    const wantCodec = options.codec;
    const wantFps   = options.fps;
    if ((wantCodec && wantCodec !== this.#capabilities?.currentCodec) ||
        (wantFps   && wantFps   !== this.#capabilities?.fps)) {
      const payload = { type: 'request_settings' };
      if (wantCodec) payload.codec = wantCodec;
      if (wantFps)   payload.fps   = wantFps;
      log.info('settings', 'Sending settings request:', payload);
      this.#ws.send(JSON.stringify(payload));
    }

    this.#setStatus('Waiting for server answer\u2026');
    log.info('offer', 'Sending SDP offer via WebSocket');
    this.#ws.send(JSON.stringify({ type: 'offer', sdp: offer.sdp }));
  }

  /**
   * Handle one signaling-socket message. Installed for both the WebRTC and the
   * ws-only paths (see connect()); `answer`/`candidate` are WebRTC-only and are
   * ignored when no peer connection exists.
   * @param {MessageEvent} evt
   */
  async #handleSignalMessage(evt) {
    const msg = JSON.parse(evt.data);
    if (msg.type === 'answer') {
      log.info('answer', `Answer received (session_id: ${msg.session_id})`);
      this.#sessionId = msg.session_id;
      log.debug('answer', 'Setting remote description');
      await this.#pc.setRemoteDescription({ type: 'answer', sdp: msg.sdp });
      log.verbose('answer', 'Remote SDP:\n' + msg.sdp);
      this.#setStatus('Waiting for media\u2026');
    } else if (msg.type === 'candidate') {
      log.debug('ice', 'Received ICE candidate from server');
      log.verbose('ice', 'Server candidate:', msg.candidate);
      await this.#pc.addIceCandidate({ candidate: msg.candidate });
      log.debug('ice', 'Remote ICE candidate added');
    } else if (msg.type === 'error') {
      log.error('websocket', `Server error: ${msg.message}`);
      this.#setStatus(`Server error: ${msg.message}`);
    } else if (msg.type === 'metrics') {
      this.#onmetrics?.(msg);
    } else if (msg.type === 'spaces' || msg.type === 'spaces_error') {
      this.dispatchEvent(new CustomEvent('spaceschange', { detail: msg }));
    } else if (msg.type === 'settings_applied') {
      log.info('settings', `Settings applied: codec=${msg.codec} fps=${msg.fps}`);
      const previousCodec = this.#capabilities?.currentCodec;
      if (this.#capabilities) {
        this.#capabilities.currentCodec = msg.codec;
        this.#capabilities.fps = msg.fps;
      }
      // A codec change under the WS fallback means the stream now carries a
      // different encoder output: reconfigure the WebCodecs decoder and ask
      // for a fresh keyframe so it can resync.
      if (this.#useWsTransport && msg.codec && msg.codec !== previousCodec) {
        this.#reconfigureWsDecoder(msg.codec);
      }
      this.dispatchEvent(new CustomEvent('settingsapplied', { detail: { codec: msg.codec, fps: msg.fps } }));
    }
  }

  disconnect() {
    if (this.#state === 'idle') return;
    this.#dc?.close();  this.#dc = null;
    this.#pc?.close();  this.#pc = null;
    this.#wsTransport?.close(); this.#wsTransport = null;
    this.#videoDecoder?.close(); this.#videoDecoder = null;
    this.#audioDecoder?.close(); this.#audioDecoder = null;
    this.#audioUnlockCleanup?.();
    this.#audioNode?.disconnect(); this.#audioNode = null;
    this.#audioCtx?.close().catch(() => {}); this.#audioCtx = null;
    const wasWs = this.#useWsTransport;
    this.#useWsTransport = false;
    if (wasWs) {
      this.dispatchEvent(new CustomEvent('transportchange', { detail: 'none' }));
    }
    this.#wsKeyframeSeen = false;
    this.#wsLastKeyframeRequestMs = 0;
    this.#ws?.close();  this.#ws = null;
    this.#stream  = null;
    this.#sessionId = null;
    // Emit status before state so the UI's statechange handler can override it
    // (e.g., with a reconnect countdown message).
    this.#setStatus('Idle');
    this.#setState('idle');
  }

  /**
   * Send a raw input event object to the compositor via the data channel,
   * or the WebSocket media socket when the fallback transport is active.
   * Silently drops the event if neither channel is open.
   */
  sendInput(obj) {
    if (this.#useWsTransport) {
      this.#wsTransport?.send(obj);
      return;
    }
    if (this.#dc?.readyState === 'open') {
      this.#dc.send(JSON.stringify(obj));
    }
  }

  /**
   * Set the compositor clipboard to the given text.
   * Silently drops the request if no channel is open.
   * @param {string} text
   */
  sendClipboardWrite(text) {
    const payload = { type: 'clipboard_write', text };
    if (this.#useWsTransport) {
      this.#wsTransport?.send(payload);
      return;
    }
    if (this.#dc?.readyState === 'open') {
      this.#dc.send(JSON.stringify(payload));
    }
  }

  // ── WebSocket fallback transport ───────────────────────────────────────

  /**
   * Switch to the WebSocket media transport after ICE failure.
   *
   * Asks the server for a stream session over the existing signaling socket,
   * then opens the returned binary WebSocket and starts decoding. The WebRTC
   * peer connection is torn down (replace: true) so only one transport runs.
   */
  async #startWsFallback() {
    // Guard against re-entry: onconnectionstatechange can fire more than once
    // (e.g. failed → closed during teardown), and the server rejects a second
    // ws_transport while one is already active.
    if (this.#wsFallbackStarting || this.#useWsTransport) return;
    this.#wsFallbackStarting = true;
    try {
      await this.#startWsFallbackInner();
    } finally {
      this.#wsFallbackStarting = false;
    }
  }

  #wsFallbackStarting = false;

  async #startWsFallbackInner() {
    if (!this.#ws || this.#ws.readyState !== WebSocket.OPEN) {
      throw new Error('signaling socket not open');
    }
    if (typeof VideoDecoder === 'undefined') {
      throw new Error('WebCodecs VideoDecoder unavailable in this browser');
    }

    // Ask the server to replace the failed WebRTC session with a WS one.
    const ready = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('ws_transport_ready timeout')), 5000);
      const onMsg = (evt) => {
        let msg;
        try { msg = JSON.parse(evt.data); } catch { return; }
        if (msg.type === 'ws_transport_ready') {
          clearTimeout(timer);
          this.#ws.removeEventListener('message', onMsg);
          resolve(msg);
        } else if (msg.type === 'error') {
          clearTimeout(timer);
          this.#ws.removeEventListener('message', onMsg);
          reject(new Error(msg.message));
        }
      };
      this.#ws.addEventListener('message', onMsg);
      this.#ws.send(JSON.stringify({ type: 'ws_transport', replace: true }));
    });

    log.info('ws-fallback', `Stream session ${ready.session_id}; opening ${ready.stream_url}`);
    this.#sessionId = ready.session_id;
    this.#useWsTransport = true;
    // Notify listeners (the tray indicator) that the active transport changed.
    this.dispatchEvent(new CustomEvent('transportchange', { detail: 'websocket' }));

    // Tear down the failed peer connection; keep the signaling socket.
    this.#pc?.close(); this.#pc = null;
    this.#dc = null;

    const transport = new WsMediaTransport();
    transport.addEventListener('frame', (e) => this.#handleWsFrame(e.detail));
    // Control-plane messages (cursor, clipboard) arrive as text frames on the
    // media socket; route them through the same event the data channel uses so
    // the UI needs no fallback-specific handling.
    transport.addEventListener('control', (e) => {
      this.dispatchEvent(new CustomEvent('dcmessage', { detail: e.detail }));
    });
    transport.addEventListener('closed', () => {
      log.warn('ws-fallback', 'Media stream closed');
      this.disconnect();
    });
    await transport.connect(ready.stream_url);
    this.#wsTransport = transport;

    // Configure the video decoder for the server's current codec.
    const codec = this.#capabilities?.currentCodec ?? 'h264';
    const cfg = webcodecsConfig(codec);
    if (!cfg) {
      // Server is streaming a codec this client cannot decode (e.g. VP9).
      log.error('ws-fallback', `Unsupported codec for WS fallback: ${codec}`);
      transport.close();
      this.#wsTransport = null;
      this.disconnect();
      return;
    }
    this.#videoDecoder = new VideoDecoder({
      output: (frame) => this.#renderWsVideoFrame(frame),
      error: (e) => {
        log.error('ws-fallback', 'Video decoder error:', e);
        // Ask for a keyframe; the decoder may resync from it.
        this.#wsTransport?.send({ type: 'keyframe_request' });
      },
    });
    this.#videoDecoder.configure({
      codec: cfg.codec,
      optimizeForLatency: true,
    });

    this.#audioCtx = new (window.AudioContext ?? window.webkitAudioContext)();
    this.#setupWsAudioDecoder();
    // Browsers create AudioContexts suspended until a user gesture. On the
    // ICE-failure path there may be no activation left, so retry resume() on
    // every later pointerdown/keydown (capture phase, before the app's own
    // handlers). The first successful resume flips #audioUnlocked in the UI.
    this.#installAudioUnlockListener();
    this.#setState('connected');
    this.#setStatus('Connected (WebSocket fallback)');
    // Announce both tracks so the UI unlocks audio like it does for WebRTC.
    this.dispatchEvent(new CustomEvent('track', { detail: { kind: 'video', id: 'ws-fallback' } }));
    this.dispatchEvent(new CustomEvent('track', { detail: { kind: 'audio', id: 'ws-fallback-audio' } }));
    log.info('ws-fallback', 'WebSocket media transport active');
  }

  /**
   * Resume the WS-fallback AudioContext on the next user gesture. Installed
   * once per fallback session; removed after the context is running.
   */
  #installAudioUnlockListener() {
    const ctx = this.#audioCtx;
    if (!ctx) return;
    const tryResume = () => {
      // resume() returns a promise; ignore rejections (e.g. context closed
      // by a disconnect racing the gesture).
      ctx.resume().catch(() => {});
    };
    if (ctx.state === 'running') { this.#audioUnlockCleanup?.(); return; }
    const onGesture = () => {
      tryResume();
      // resume() is async: the state may still be 'suspended' right after the
      // call. Check again on the next microtask so a successful resume removes
      // the listeners without waiting for another gesture.
      queueMicrotask(() => {
        if (ctx.state === 'running' || ctx.state === 'closed') this.#audioUnlockCleanup?.();
      });
    };
    // Capture phase: run before the app's own gesture handlers, and keep
    // firing until the context actually starts (one gesture may not be
    // enough if the browser rejects the first resume attempt).
    window.addEventListener('pointerdown', onGesture, true);
    window.addEventListener('keydown', onGesture, true);
    this.#audioUnlockCleanup = () => {
      window.removeEventListener('pointerdown', onGesture, true);
      window.removeEventListener('keydown', onGesture, true);
      this.#audioUnlockCleanup = null;
    };
  }

  #audioUnlockCleanup = null;

  /**
   * Handle one decoded media frame from the WS stream.
   * @param {{ kind: number, ptsMs: number, payload: Uint8Array }} frame
   */
  #handleWsFrame(frame) {
    if (frame.kind === FRAME_AUDIO_OPUS) {
      this.#playWsAudio(frame.payload, frame.ptsMs);
      return;
    }
    if (!this.#videoDecoder || this.#videoDecoder.state !== 'configured') return;
    // Ask the server for a keyframe when we see a delta before any keyframe.
    // Throttled to one request per second: without it every delta frame would
    // fire a request until the first keyframe lands, spamming the socket.
    if (frame.kind !== FRAME_VIDEO_KEY && !this.#wsKeyframeSeen) {
      const now = performance.now();
      if (now - this.#wsLastKeyframeRequestMs >= 1000) {
        this.#wsLastKeyframeRequestMs = now;
        this.#wsTransport?.send({ type: 'keyframe_request' });
      }
      return;
    }
    if (frame.kind === FRAME_VIDEO_KEY) this.#wsKeyframeSeen = true;
    this.#videoDecoder.decode(new EncodedVideoChunk({
      type: frame.kind === FRAME_VIDEO_KEY ? 'key' : 'delta',
      timestamp: frame.ptsMs * 1000, // µs
      data: frame.payload,
    }));
  }

  #wsKeyframeSeen = false;

  /**
   * Reconfigure the WS-fallback VideoDecoder after a server-side codec switch
   * (the UI's codec selector sends `request_settings`; the server replies with
   * `settings_applied`). The decoder can only carry one codec at a time, so it
   * is reset and reconfigured for the new stream. Frames from the old codec
   * that were still in flight are dropped by the WebCodecs spec; the encoder
   * restarts with a keyframe (forced on reinit), which resyncs the decoder.
   *
   * @param {string} codec - Lumen codec name (h264, h265/hevc, av1, vp9).
   */
  #reconfigureWsDecoder(codec) {
    const cfg = webcodecsConfig(codec);
    if (!cfg) {
      // The server switched to a codec this client cannot decode (e.g. VP9,
      // which the raw WS framing does not support). Drop back to idle so the
      // UI can surface it, rather than leaving a frozen canvas.
      log.error('ws-fallback', `Codec '${codec}' not decodable over WS fallback; disconnecting`);
      this.disconnect();
      return;
    }
    const decoder = this.#videoDecoder;
    if (!decoder) return;
    try {
      decoder.configure({ codec: cfg.codec, optimizeForLatency: true });
      log.info('ws-fallback', `VideoDecoder reconfigured for codec '${codec}'`);
    } catch (e) {
      // Reconfiguring the same config object can throw; a fresh instance is
      // always acceptable.
      log.warn('ws-fallback', 'In-place decoder reconfigure failed; recreating:', e);
      try { decoder.close(); } catch { /* already closed */ }
      this.#videoDecoder = new VideoDecoder({
        output: (frame) => this.#renderWsVideoFrame(frame),
        error: (err) => {
          log.error('ws-fallback', 'Video decoder error:', err);
          // Ask for a keyframe; the decoder may resync from it.
          this.#wsTransport?.send({ type: 'keyframe_request' });
        },
      });
      this.#videoDecoder.configure({ codec: cfg.codec, optimizeForLatency: true });
    }
    // The new stream starts with a keyframe; wait for it rather than feeding
    // stale deltas into the fresh decoder.
    this.#wsKeyframeSeen = false;
    this.#wsLastKeyframeRequestMs = 0;
    this.#wsTransport?.send({ type: 'keyframe_request' });
  }

  /**
   * Render a decoded VideoFrame through the renderer attached by the UI
   * (a VideoFrameRenderer over a canvas). Frames are always closed after
   * rendering to avoid leaking decoder resources.
   * @param {VideoFrame} frame
   */
  #renderWsVideoFrame(frame) {
    try {
      this.#videoRenderer?.render(frame);
    } finally {
      frame.close();
    }
  }

  #videoRenderer = null;

  /**
   * Attach a renderer (VideoFrameRenderer or compatible `{ render(frame) }`)
   * for WS-fallback video. Called by the UI once its canvas exists.
   * @param {{ render: (f: VideoFrame) => void }} renderer
   */
  setVideoRenderer(renderer) {
    this.#videoRenderer = renderer;
  }

  // ── WS audio: WebCodecs AudioDecoder + AudioWorklet ring buffer ────────

  /**
   * Set up the Opus audio path: an AudioDecoder feeding decoded PCM into a
   * ScriptProcessor-driven playback loop. Video-only is an acceptable
   * degradation if AudioDecoder is unavailable.
   */
  #setupWsAudioDecoder() {
    if (typeof AudioDecoder === 'undefined') {
      log.warn('ws-fallback', 'AudioDecoder unavailable; WS fallback is video-only');
      return;
    }
    this.#audioDecoder = new AudioDecoder({
      output: (frame) => this.#enqueuePcm(frame),
      error: (e) => log.warn('ws-fallback', 'Audio decoder error:', e),
    });
    // Opus in WebCodecs: the server sends bare Opus packets; AudioDecoder
    // accepts them with codec 'opus' and no description.
    this.#audioDecoder.configure({
      codec: 'opus',
      sampleRate: 48000,
      numberOfChannels: 2,
    });
    this.#audioPlaybackStart();
  }

  #audioDecoder = null;
  #pcmRing = null;       // Float32Array ring of decoded samples
  #pcmRingWrite = 0;
  #pcmRingRead = 0;
  #audioNode = null;

  /**
   * Start a ScriptProcessor that drains the PCM ring into speakers.
   * ScriptProcessor is deprecated but universally supported and fine for a
   * fallback path; AudioWorklet would need an extra module file.
   */
  #audioPlaybackStart() {
    const ctx = this.#audioCtx;
    if (!ctx) return;
    const ringSize = 48000 * 2; // 1s of stereo
    this.#pcmRing = new Float32Array(ringSize);
    try {
      this.#audioNode = ctx.createScriptProcessor(4096, 0, 2);
      this.#audioNode.onaudioprocess = (e) => {
        const outL = e.outputBuffer.getChannelData(0);
        const outR = e.outputBuffer.getChannelData(1);
        for (let i = 0; i < outL.length; i++) {
          if (this.#pcmRingRead === this.#pcmRingWrite) {
            outL[i] = 0; outR[i] = 0; // underrun: silence
            continue;
          }
          outL[i] = this.#pcmRing[this.#pcmRingRead];
          outR[i] = this.#pcmRing[(this.#pcmRingRead + 1) % this.#pcmRing.length];
          this.#pcmRingRead = (this.#pcmRingRead + 2) % this.#pcmRing.length;
        }
      };
      this.#audioNode.connect(ctx.destination);
    } catch (e) {
      log.warn('ws-fallback', 'Audio playback setup failed:', e);
    }
  }

  /**
   * Queue decoded PCM samples into the ring buffer (interleaved L/R).
   * @param {AudioData} frame
   */
  #enqueuePcm(frame) {
    if (!this.#pcmRing) { frame.close(); return; }
    try {
      const samples = frame.numberOfFrames;
      const channels = frame.numberOfChannels ?? 2;
      // One copyTo per channel plane; each returns a Float32Array of
      // `samples` floats for that plane (f32-planar layout).
      const planes = [];
      for (let c = 0; c < channels; c++) {
        planes.push(frame.copyTo({
          planeIndex: c,
          format: 'f32-planar',
          frameCount: samples,
        }));
      }
      for (let i = 0; i < samples; i++) {
        for (let c = 0; c < channels; c++) {
          const next = (this.#pcmRingWrite + 1) % this.#pcmRing.length;
          if (next === this.#pcmRingRead) break; // ring full: drop remainder
          this.#pcmRing[this.#pcmRingWrite] = planes[c][i] ?? 0;
          this.#pcmRingWrite = next;
        }
      }
    } catch (e) {
      log.debug('ws-fallback', 'PCM enqueue failed:', e);
    } finally {
      frame.close();
    }
  }

  /**
   * Feed one Opus packet to the audio decoder (or drop if unavailable).
   * @param {Uint8Array} data - raw Opus packet bytes
   * @param {number} ptsMs
   */
  #playWsAudio(data, ptsMs) {
    const dec = this.#audioDecoder;
    if (!dec || dec.state !== 'configured') return;
    try {
      dec.decode(new EncodedAudioChunk({
        type: 'key', // Opus packets are self-contained for our purposes
        timestamp: ptsMs * 1000,
        data,
      }));
    } catch (e) {
      log.debug('ws-fallback', 'Audio decode enqueue failed:', e);
    }
  }

  /**
   * Send a resize request to the server over the signaling WebSocket.
   * @param {number} width  - New compositor width in pixels (must be positive and even).
   * @param {number} height - New compositor height in pixels (must be positive and even).
   */
  sendResize(width, height) {
    if (this.#ws && this.#ws.readyState === WebSocket.OPEN) {
      this.#ws.send(JSON.stringify({ type: 'resize', width, height }));
    }
  }

  requestSpaces(id) {
    if (!this.#spacesEnabled || this.#state !== 'connected' || this.#ws?.readyState !== WebSocket.OPEN) return false;
    this.#ws.send(JSON.stringify(id === undefined ? { type: 'get_spaces' } : { type: 'select_space', id }));
    return true;
  }

  /**
   * Request a server-wide codec or FPS change via the signaling WebSocket.
   * The server responds with a `settings_applied` message on success.
   * @param {{ codec?: string, fps?: number }} settings
   */
  sendRequestSettings({ codec, fps } = {}) {
    if (this.#ws?.readyState === WebSocket.OPEN) {
      const payload = { type: 'request_settings' };
      if (codec !== undefined) payload.codec = codec;
      if (fps   !== undefined) payload.fps   = fps;
      this.#ws.send(JSON.stringify(payload));
    }
  }

  /**
   * Subscribe or unsubscribe from server-side metrics streaming.
   * When enabled, the server pushes a `metrics` message ~1 Hz via WebSocket.
   * @param {boolean} enabled
   */
  sendMetricsSubscription(enabled) {
    if (this.#ws && this.#ws.readyState === WebSocket.OPEN) {
      this.#ws.send(JSON.stringify({ type: 'metrics_subscription', enabled }));
    }
  }

  /**
   * Callback invoked each time the server pushes a metrics snapshot.
   * Set to a function to receive updates, or null to stop receiving them.
   * @type {((metrics: object) => void) | null}
   */
  get onmetrics() { return this.#onmetrics; }
  set onmetrics(fn) { this.#onmetrics = fn; }

  /**
   * Collect WebRTC stats and return a structured snapshot.
   * Returns null if not connected.
   */
  async getStats() {
    if (!this.#pc) return null;
    const reports = await this.#pc.getStats();
    return summarizeStats(reports);
  }

  // ── private helpers ──────────────────────────────────────────────────────────

  #setState(s) {
    this.#state = s;
    this.dispatchEvent(new CustomEvent('statechange', { detail: s }));
  }

  #setStatus(msg) {
    this.dispatchEvent(new CustomEvent('statuschange', { detail: msg }));
  }
}
