/**
 * lumen-ui.mjs — DOM UI layer for Lumen.
 *
 * Binds a LumenClient instance to DOM elements. Orchestrates the sub-modules
 * in ./ui/ and manages the remaining UI concerns: state-driven button/video
 * updates, fullscreen/pointer-lock lifecycle, clipboard sync, stats display,
 * and audio autoplay unlock.
 */

import { CursorManager }     from './ui/cursor.mjs';
import { InputHandler }      from './ui/input.mjs';
import { GamepadController } from './ui/gamepad.mjs';
import { GamepadMapper }     from './ui/gamepad-mapper.mjs';
import { ResizeManager }     from './ui/resize.mjs';
import { TouchHandler }      from './ui/touch.mjs';
import { updateTransportIndicator } from './ui/transport-indicator.mjs';
import { FloatingKeyboard }  from './ui/keyboard-button.mjs';
import { PerformanceMonitor } from './lumen-perf.mjs';
import { ProfileLogger, profileRequested } from './lumen-profile.mjs';
import { logger, Level }     from './lumen-debug.mjs';
import { compositorToDisplayCoords } from './ui/coords.mjs';

export class LumenUI {
  #client;
  #els;         // { video, videoContainer, cursorCanvas, perfCanvas, perfToggle,
                //   debugToggle, debugLevel, debugLevelRow,
                //   btnConnect,
                //   btnFullscreen, statusEl, fullscreenHint, clipboardInput,
                //   splash, splashStatus,
                //   displayAuto, displayFixed, displayFixedControls,
                //   displayPreset720p, displayPreset1080p,
                //   displayCustomW, displayCustomH, displayApply,
                //   uiScaleRow, uiScaleToggle,
                //   macModeToggle,
                //   gamepadList }
  #cursor;      // CursorManager
  #input;       // InputHandler
  #gamepad;     // GamepadController
  #resize;      // ResizeManager
  #perf;        // PerformanceMonitor
  #profile;     // ProfileLogger | null (active when ?profile=1 or overlay on)
  #touch;       // TouchHandler | null (only on touch-capable devices)
  #keyboard;    // FloatingKeyboard | null (only on touch-capable devices)

  #audioUnlocked       = false;
  #clipboardDebounceTimer = null;
  #connectedGamepads   = new Map(); // gamepad index → { name, mapping }
  #wsCanvas            = null;     // fallback-transport canvas (null when WebRTC)

  // Auto-reconnect state.
  #intentionalDisconnect = false; // true when the user clicked Disconnect
  #reconnectAttempt      = 0;     // resets to 0 on successful connect
  #reconnectTimer        = null;  // setTimeout handle for next reconnect
  #reconnectCountdown    = null;  // setInterval handle for countdown display

  // Keys to capture via the Keyboard Lock API when in fullscreen.
  // Supported only in Chromium-based browsers when fullscreen is active.
  static #LOCKABLE_KEYS = [
    'Escape', 'Tab',
    'MetaLeft', 'MetaRight',
    'AltLeft', 'AltRight',
    'F1','F2','F3','F4','F5','F6','F7','F8','F9','F10','F11','F12',
    'F13','F14','F15','F16','F17','F18','F19','F20','F21','F22','F23','F24',
  ];

  /**
   * @param {import('./lumen-client.mjs').LumenClient} client
   * @param {{ video: HTMLVideoElement,
   *           videoContainer: HTMLElement,
   *           cursorCanvas: HTMLCanvasElement,
   *           perfCanvas: HTMLCanvasElement,
   *           perfToggle: HTMLInputElement,
   *           btnCopyMetrics: HTMLButtonElement,
   *           debugToggle: HTMLInputElement,
   *           debugLevel: HTMLSelectElement,
   *           debugLevelRow: HTMLElement,
   *           btnConnect: HTMLButtonElement,
   *           macModeToggle: HTMLInputElement,
   *           btnFullscreen: HTMLButtonElement,
   *           statusEl: HTMLElement,
   *           fullscreenHint: HTMLElement,
   *           clipboardInput: HTMLTextAreaElement,
   *           splash: HTMLElement,
   *           splashStatus: HTMLElement,
   *           displayAuto: HTMLButtonElement,
   *           displayFixed: HTMLButtonElement,
   *           displayFixedControls: HTMLElement,
   *           displayPreset720p: HTMLButtonElement,
   *           displayPreset1080p: HTMLButtonElement,
   *           displayCustomW: HTMLInputElement,
   *           displayCustomH: HTMLInputElement,
   *           displayApply: HTMLButtonElement }} elements
   */
  constructor(client, elements) {
    this.#client = client;
    this.#els    = elements;

    // Restore Mac Mode preference before constructing InputHandler.
    if (elements.macModeToggle) {
      elements.macModeToggle.checked = localStorage.getItem('lumen.macMode') === 'true';
      elements.macModeToggle.addEventListener('change', () => {
        localStorage.setItem('lumen.macMode', elements.macModeToggle.checked);
      });
    }

    const { video, videoContainer, cursorCanvas, perfCanvas } = elements;

    this.#cursor  = new CursorManager(cursorCanvas, video);
    this.#input   = new InputHandler(video, client, this.#cursor, () => this.#tryUnlockAudio(), elements.macModeToggle);
    this.#gamepad = new GamepadController(client, {
      onConnect:    (index, name, mapping) => this.#onGamepadConnect(index, name, mapping),
      onDisconnect: (index)                => this.#onGamepadDisconnect(index),
    });
    this.#resize  = new ResizeManager(video, videoContainer, client, this.#cursor);
    this.#perf    = new PerformanceMonitor(perfCanvas, client, video);
    // Profiling sampler: started when the URL asks for it (?profile=1) or
    // when the perf overlay is toggled on; stopped on disconnect/overlay off.
    this.#profile = profileRequested()
      ? new ProfileLogger(client, { verbose: true })
      : null;

    // Touch and keyboard support — only on devices that support touch input.
    if ('ontouchstart' in window) {
      this.#input.setTouchActive(true);
      this.#touch = new TouchHandler(
        videoContainer,
        video,
        client,
        () => this.#input.getMousePos(),
        (x, y) => {
          this.#input.setMousePos(x, y);
          const dp = compositorToDisplayCoords(video, x, y);
          this.#cursor.moveTo(dp.x, dp.y);
        },
      );
      this.#touch.bind();
      this.#keyboard = new FloatingKeyboard(client);
    } else {
      this.#touch    = null;
      this.#keyboard = null;
    }

    this.#cursor.init();
    this.#input.bind();
    this.#gamepad.bind();
    this.#resize.bind();

    this.#bindClientEvents();
    this.#bindTransportIndicator();
    this.#bindControlEvents();
    this.#bindFullscreenEvents();
    this.#bindClipboardPanel();
    this.#bindDisplayMode();
    this.#bindUiScaleToggle();
    this.#bindSplashEvents();
    this.#bindPerfToggle();
    this.#bindDebugToggle();
    this.#bindStreamSettings();
  }

  // ── client event bindings ────────────────────────────────────────────────────

  /**
   * Read-only transport indicator in the tray. Shows which media transport is
   * active (WebRTC or the WebSocket fallback); there is no way to change it
   * from the UI — the client decides after ICE failure.
   */
  #bindTransportIndicator() {
    const row = this.#els.transportRow;
    if (!row) return;
    const badge = this.#els.transportValue;

    const update = (transport) => updateTransportIndicator(row, badge, transport);

    this.#client.addEventListener('transportchange', (e) => update(e.detail));
    // Sync on state changes too: covers reconnects and the initial page load
    // (the client starts idle with no transport).
    this.#client.addEventListener('statechange', () => {
      update(this.#client.usingWsTransport ? 'websocket' : this.#client.state === 'connected' ? 'webrtc' : 'none');
    });
    update('none');
  }

  #bindSplashEvents() {
    const { video, splash } = this.#els;
    if (!splash) return;
    video.addEventListener('playing', () => {
      splash.classList.add('hidden');
    });
  }

  #bindClientEvents() {
    const { video, statusEl, btnConnect } = this.#els;

    this.#client.addEventListener('statuschange', (e) => {
      statusEl.textContent = e.detail;
      if (this.#els.splashStatus) this.#els.splashStatus.textContent = e.detail;
    });

    this.#client.addEventListener('statechange', (e) => {
      const state = e.detail;
      if (state === 'idle') {
        btnConnect.textContent = 'Connect';
        btnConnect.disabled    = false;
      } else if (state === 'connecting') {
        btnConnect.textContent = 'Connecting\u2026';
        btnConnect.disabled    = true;
      } else if (state === 'connected') {
        btnConnect.textContent = 'Disconnect';
        btnConnect.disabled    = false;
      }
      this.#els.btnFullscreen.disabled = state !== 'connected';

      if (state === 'connected') {
        this.#cancelReconnect();
        this.#reconnectAttempt = 0;
        // WS fallback renders to a canvas, not the <video> element: attach
        // the frame renderer when that transport is active.
        if (this.#client.usingWsTransport) {
          this.#attachWsRenderer(video);
        }
        video.focus();
        if (this.#els.perfToggle?.checked) {
          this.#perf.start();
          this.#client.sendMetricsSubscription(true);
        }
        this.#profile?.start();
        // Send the current size immediately so the compositor matches the viewport.
        this.#resize.sendCurrentSize();
        // Re-sync any gamepads that connected before the data channel was open,
        // or that were active during a previous session (reconnect case).
        this.#gamepad.resync();
        this.#keyboard?.show();
      } else if (state === 'idle') {
        this.#perf.stop();
        this.#profile?.stop();
        this.#gamepad.stop();
        this.#connectedGamepads.clear();
        this.#updateGamepadList();
        this.#audioUnlocked  = false;
        this.#detachWsRenderer(video);
        video.srcObject      = null;
        video.muted          = true;
        // Clear the canvas cursor and reset state.
        this.#cursor.clear();
        // Exit fullscreen/pointer-lock if the session ends.
        if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
        // Show splash screen again.
        if (this.#els.splash) {
          this.#els.splash.classList.remove('hidden');
        }
        if (this.#intentionalDisconnect) {
          this.#intentionalDisconnect = false;
          this.#reconnectAttempt = 0;
        } else {
          this.#scheduleReconnect();
        }
        this.#keyboard?.hide();
      }
    });

    this.#client.addEventListener('track', (e) => {
      // Keep video element's srcObject in sync with the client's stream.
      if (video.srcObject !== this.#client.stream) {
        video.srcObject = this.#client.stream;
      }
      // Unmute when the audio track arrives. The video element starts muted to
      // satisfy browser autoplay policy; we defer unmuting until the first user
      // interaction (click or keypress) which provides the required gesture.
      if (e.detail.kind === 'audio') {
        this.#tryUnlockAudio();
      }
    });

    this.#client.addEventListener('dcmessage', (e) => {
      const msg = e.detail;
      if (msg.type === 'cursor_update') this.#cursor.apply(msg).catch(console.warn);
      else if (msg.type === 'clipboard_update') this.#applyClipboard(msg);
      else if (msg.type === 'haptic') this.#gamepad.handleHaptic(msg);
      else console.warn('[lumen] dcmessage unknown type:', msg.type);
    });
  }

  /**
   * Wire a canvas-based frame renderer over the <video> element when the
   * WebSocket fallback transport is active. The canvas is swapped into the
   * video's DOM position so CSS/layout keep working unchanged.
   *
   * Rendering strategy: draw decoded VideoFrames with `ctx.drawImage(frame)`
   * (VideoFrame is a CanvasImageSource in all WebCodecs browsers). This
   * avoids depending on the experimental VideoFrameRenderer global.
   *
   * @param {HTMLVideoElement} video
   */
  #attachWsRenderer(video) {
    if (this.#wsCanvas) return;
    const canvas = document.createElement('canvas');
    canvas.id = 'video-canvas';
    // The <video> is styled via the tag selector in style.css, so copy its
    // class/style attributes and give the canvas an explicit equivalent rule
    // (see #ensureWsCanvasCss) — otherwise it renders unscaled at intrinsic
    // resolution with no contain letterboxing.
    for (const attr of ['class', 'style']) {
      if (video.hasAttribute(attr)) canvas.setAttribute(attr, video.getAttribute(attr));
    }
    this.#ensureWsCanvasCss();
    video.replaceWith(canvas);
    this.#wsCanvas = canvas;
    // Keyboard listeners live directly on the media element and coordinate
    // math reads its rect/intrinsic size; retarget every consumer at the
    // canvas so input, cursor scaling, and resize observation keep working.
    this.#input.retargetMediaElement(canvas);
    this.#cursor.retargetMediaElement(canvas);
    this.#resize.retargetMediaElement(canvas);
    if (this.#touch) this.#touch.retargetMediaElement(canvas);

    const ctx = canvas.getContext('2d');
    if (!ctx) {
      console.warn('[lumen] could not get 2d context for WS fallback canvas');
      return;
    }
    this.#client.setVideoRenderer({
      render: (frame) => {
        // Resize the canvas to match the first frame (and any resolution
        // change afterwards); drawImage handles scaling.
        if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
          canvas.width = frame.displayWidth;
          canvas.height = frame.displayHeight;
        }
        ctx.drawImage(frame, 0, 0);
      },
    });
  }

  /** Remove the WS fallback canvas and restore the <video> element. */
  #detachWsRenderer(video) {
    if (!this.#wsCanvas) return;
    this.#client.setVideoRenderer(null);
    this.#wsCanvas.replaceWith(video);
    this.#wsCanvas = null;
    // Point every consumer back at the restored <video> element.
    this.#input.retargetMediaElement(video);
    this.#cursor.retargetMediaElement(video);
    this.#resize.retargetMediaElement(video);
    if (this.#touch) this.#touch.retargetMediaElement(video);
  }

  /**
   * Inject the stylesheet rule for #video-canvas once. The <video> element is
   * styled via a tag selector, so a canvas swapped into its place would be
   * unstyled (intrinsic-size pixels, no object-fit:contain letterboxing,
   * wrong cursor). Mirrors the video rule exactly.
   */
  #ensureWsCanvasCss() {
    if (document.getElementById('lumen-ws-canvas-css')) return;
    const style = document.createElement('style');
    style.id = 'lumen-ws-canvas-css';
    style.textContent =
      '#video-canvas {\n'
      + '  width: 100%; height: 100%;\n'
      + '  display: block;\n'
      + '  object-fit: contain;\n'
      + '  background: #000;\n'
      + '  cursor: none;\n'
      + '  outline: none;\n'
      + '}\n';
    document.head.appendChild(style);
  }

  // ── control button bindings ──────────────────────────────────────────────────

  #bindControlEvents() {
    const { btnConnect } = this.#els;
    btnConnect.addEventListener('click', () => {
      if (this.#client.state === 'connected') {
        this.#intentionalDisconnect = true;
        this.#cancelReconnect();
        this.#client.disconnect();
      } else {
        this.#cancelReconnect();
        this.#reconnectAttempt = 0;
        this.#client.connect(undefined, this.#getStreamSettingsOptions());
      }
    });
  }

  // ── auto-reconnect ────────────────────────────────────────────────────────────

  /** Schedule the next reconnect attempt with exponential backoff (capped at 30s). */
  #scheduleReconnect() {
    const attempt = ++this.#reconnectAttempt;
    const delay   = Math.min(1000 * (2 ** (attempt - 1)), 30_000);
    let remaining = Math.ceil(delay / 1000);

    const updateCountdown = () => {
      this.#setStatusAll(`Reconnecting in ${remaining}s\u2026`);
    };
    updateCountdown();

    this.#reconnectCountdown = setInterval(() => {
      remaining--;
      if (remaining > 0) {
        updateCountdown();
      } else {
        clearInterval(this.#reconnectCountdown);
        this.#reconnectCountdown = null;
      }
    }, 1000);

    this.#reconnectTimer = setTimeout(async () => {
      this.#reconnectTimer = null;
      clearInterval(this.#reconnectCountdown);
      this.#reconnectCountdown = null;
      // Re-probe immediately before connecting.  The initial probe at the top
      // of this method may have silently swallowed a network error (server was
      // unreachable), so by the time the timer fires the server may be back up
      // but the session is expired.  This second probe catches that case.
      if (await this.#probeAuth()) {
        this.#client.connect(undefined, this.#getStreamSettingsOptions());
      }
    }, delay);

    // Probe immediately to surface auth failures early — avoids waiting the
    // full countdown before detecting an expired session.  If the server is
    // unreachable right now the probe is silently ignored and the pre-connect
    // probe above handles it once the server comes back.
    this.#probeAuth();
  }

  /**
   * Fetch /api/config to check whether the session is still authenticated.
   * Returns false and triggers a page reload when the session has expired so
   * the OAuth2 flow can re-authenticate; returns true otherwise (including
   * when the server is unreachable, so the normal reconnect loop handles it).
   *
   * @returns {Promise<boolean>} true → proceed with connect, false → reloading
   */
  async #probeAuth() {
    try {
      // Use redirect:'manual' so the browser does not follow the OAuth2 redirect
      // to the auth server (which would be cross-origin and trigger a CORS error).
      // A redirect response comes back as type='opaqueredirect' with status 0.
      // cache:'no-store' prevents a stale 200 from masking an expired session.
      const res = await fetch('/api/config', {
        credentials: 'include',
        redirect: 'manual',
        cache: 'no-store',
      });
      if (res.status === 401 || res.status === 403 || res.type === 'opaqueredirect') {
        this.#cancelReconnect();
        this.#setStatusAll('Session expired \u2014 reloading\u2026');
        location.reload();
        return false;
      }
    } catch {
      // Network is down or server unreachable — normal reconnect will handle it.
    }
    return true;
  }

  /** Cancel any pending reconnect timer and countdown. */
  #cancelReconnect() {
    clearTimeout(this.#reconnectTimer);
    clearInterval(this.#reconnectCountdown);
    this.#reconnectTimer     = null;
    this.#reconnectCountdown = null;
  }

  /** Update both the tray status element and the splash status element. */
  #setStatusAll(msg) {
    if (this.#els.statusEl)    this.#els.statusEl.textContent    = msg;
    if (this.#els.splashStatus) this.#els.splashStatus.textContent = msg;
  }

  // ── fullscreen + pointer lock + keyboard lock ────────────────────────────────

  #bindFullscreenEvents() {
    const { btnFullscreen } = this.#els;
    btnFullscreen.addEventListener('click', () => this.#enterFullscreen());
    document.addEventListener('fullscreenchange',  () => this.#handleFullscreenChange());
    document.addEventListener('pointerlockchange', () => this.#handlePointerLockChange());
    document.addEventListener('pointerlockerror',  () => {
      console.warn('[lumen] pointer lock request failed');
    });
  }

  /**
   * The media element that should own pointer lock and fullscreen focus.
   * Under the WS fallback the <video> is swapped for a canvas (see
   * #attachWsRenderer); requesting pointer lock on the detached video would
   * silently fail, so retarget at the live element.
   */
  #mediaElement() {
    return this.#wsCanvas ?? this.#els.video;
  }

  async #enterFullscreen() {
    const container = this.#els.videoContainer ?? this.#mediaElement();
    try {
      await container.requestFullscreen({ navigationUI: 'hide' });
    } catch (err) {
      console.warn('[lumen] requestFullscreen failed:', err);
    }
  }

  async #handleFullscreenChange() {
    const { btnFullscreen, fullscreenHint } = this.#els;
    const media = this.#mediaElement();
    if (document.fullscreenElement) {
      // Entered fullscreen — request pointer lock then keyboard lock.
      try {
        await media.requestPointerLock({ unadjustedMovement: true });
      } catch {
        // unadjustedMovement not supported in all browsers; fall back.
        media.requestPointerLock();
      }
      // Keyboard Lock: capture OS-level keys (Chromium only, no-op elsewhere).
      await navigator.keyboard?.lock(LumenUI.#LOCKABLE_KEYS).catch(() => {});
      btnFullscreen.textContent = '✕ Exit Fullscreen';
      fullscreenHint.classList.add('visible');
    } else {
      // Exited fullscreen — pointer lock and keyboard lock are released automatically.
      navigator.keyboard?.unlock();
      btnFullscreen.textContent = '⛶ Fullscreen';
      fullscreenHint.classList.remove('visible');
      this.#input.onPointerLockReleased();
      media.focus();
    }
  }

  #handlePointerLockChange() {
    const media = this.#mediaElement();
    if (document.pointerLockElement === media) {
      // The canvas has no intrinsic video size until the first frame decodes;
      // fall back to the compositor default, matching the old <video> behavior.
      const vw = media.videoWidth  ?? media.width;
      const vh = media.videoHeight ?? media.height;
      this.#input.onPointerLockAcquired(vw || 1920, vh || 1080);
    } else {
      this.#input.onPointerLockReleased();
    }
  }

  // ── display mode controls ────────────────────────────────────────────────────

  /** Supported fixed-size presets as [width, height] CSS-pixel pairs. */
  static #PRESETS = {
    '720p':  [1280,  720],
    '1080p': [1920, 1080],
  };

  #bindDisplayMode() {
    const {
      displayAuto, displayFixed, displayFixedControls,
      displayPreset720p, displayPreset1080p,
      displayCustomW, displayCustomH, displayApply,
      uiScaleRow,
    } = this.#els;

    if (!displayAuto) return; // elements not present (graceful degradation)

    const setActiveToggle = (mode) => {
      displayAuto.classList.toggle('active',  mode === 'auto');
      displayFixed.classList.toggle('active', mode === 'fixed');
      displayFixedControls.style.display = mode === 'fixed' ? '' : 'none';
      if (uiScaleRow) uiScaleRow.style.display = mode === 'auto' ? '' : 'none';
      if (mode === 'auto') {
        document.body.classList.remove('fixed-mode');
      } else {
        document.body.classList.add('fixed-mode');
      }
    };

    const setActivePreset = (key) => {
      displayPreset720p.classList.toggle('active',  key === '720p');
      displayPreset1080p.classList.toggle('active', key === '1080p');
    };

    const applyFixed = (w, h) => {
      const cw = Math.max(2, (Math.round(w) & ~1));
      const ch = Math.max(2, (Math.round(h) & ~1));
      this.#resize.setFixedMode(cw, ch);
    };

    displayAuto.addEventListener('click', () => {
      setActiveToggle('auto');
      setActivePreset(null);
      this.#resize.setAutoMode();
      localStorage.setItem('lumen.displayMode', 'auto');
    });

    displayFixed.addEventListener('click', () => {
      setActiveToggle('fixed');
      // Apply the currently-active preset (or 1280×720 as default).
      const [w, h] = LumenUI.#PRESETS['720p'];
      setActivePreset('720p');
      displayCustomW.value = '';
      displayCustomH.value = '';
      applyFixed(w, h);
      localStorage.setItem('lumen.displayMode',   'fixed');
      localStorage.setItem('lumen.displayPreset', '720p');
      localStorage.removeItem('lumen.displayW');
      localStorage.removeItem('lumen.displayH');
    });

    displayPreset720p.addEventListener('click', () => {
      const [w, h] = LumenUI.#PRESETS['720p'];
      setActivePreset('720p');
      displayCustomW.value = '';
      displayCustomH.value = '';
      applyFixed(w, h);
      localStorage.setItem('lumen.displayMode',   'fixed');
      localStorage.setItem('lumen.displayPreset', '720p');
      localStorage.removeItem('lumen.displayW');
      localStorage.removeItem('lumen.displayH');
    });

    displayPreset1080p.addEventListener('click', () => {
      const [w, h] = LumenUI.#PRESETS['1080p'];
      setActivePreset('1080p');
      displayCustomW.value = '';
      displayCustomH.value = '';
      applyFixed(w, h);
      localStorage.setItem('lumen.displayMode',   'fixed');
      localStorage.setItem('lumen.displayPreset', '1080p');
      localStorage.removeItem('lumen.displayW');
      localStorage.removeItem('lumen.displayH');
    });

    displayApply.addEventListener('click', () => {
      const w = parseInt(displayCustomW.value, 10);
      const h = parseInt(displayCustomH.value, 10);
      if (!w || !h || w < 2 || h < 2) return;
      setActivePreset(null);
      applyFixed(w, h);
      localStorage.setItem('lumen.displayMode',   'fixed');
      localStorage.setItem('lumen.displayPreset', '');
      localStorage.setItem('lumen.displayW', String(w));
      localStorage.setItem('lumen.displayH', String(h));
    });

    // Allow pressing Enter in either custom input to apply.
    [displayCustomW, displayCustomH].forEach(el => {
      el.addEventListener('keydown', (e) => {
        if (e.key === 'Enter') displayApply.click();
      });
    });

    // Restore saved display mode.
    const savedMode   = localStorage.getItem('lumen.displayMode');
    const savedPreset = localStorage.getItem('lumen.displayPreset');
    const savedW      = localStorage.getItem('lumen.displayW');
    const savedH      = localStorage.getItem('lumen.displayH');
    if (savedMode === 'fixed') {
      setActiveToggle('fixed');
      if (savedPreset && LumenUI.#PRESETS[savedPreset]) {
        const [w, h] = LumenUI.#PRESETS[savedPreset];
        setActivePreset(savedPreset);
        applyFixed(w, h);
      } else if (savedW && savedH) {
        const w = parseInt(savedW, 10);
        const h = parseInt(savedH, 10);
        if (w >= 2 && h >= 2) {
          displayCustomW.value = savedW;
          displayCustomH.value = savedH;
          applyFixed(w, h);
        }
      }
    }
  }

  // ── UI-scale-aware toggle ─────────────────────────────────────────────────────

  #bindUiScaleToggle() {
    const { uiScaleToggle } = this.#els;
    if (!uiScaleToggle) return;

    const saved = localStorage.getItem('lumen.uiScaleAware') === '1';
    uiScaleToggle.checked = saved;
    this.#resize.setUiScaleAware(saved);

    uiScaleToggle.addEventListener('change', () => {
      const enabled = uiScaleToggle.checked;
      localStorage.setItem('lumen.uiScaleAware', enabled ? '1' : '0');
      this.#resize.setUiScaleAware(enabled);
    });
  }

  // ── gamepad detection ────────────────────────────────────────────────────────

  #onGamepadConnect(index, name, mapping) {
    this.#connectedGamepads.set(index, { name, mapping });
    this.#updateGamepadList();
  }

  #onGamepadDisconnect(index) {
    this.#connectedGamepads.delete(index);
    this.#updateGamepadList();
  }

  #updateGamepadList() {
    const el = this.#els.gamepadList;
    if (!el) return;
    if (this.#connectedGamepads.size === 0) {
      el.innerHTML = '<span class="gamepad-none">No controllers detected</span>';
      return;
    }
    el.innerHTML = '';
    for (const [index, { name, mapping }] of this.#connectedGamepads) {
      const isNonStandard = mapping !== 'standard';

      const entry = document.createElement('div');
      entry.className = isNonStandard ? 'gamepad-entry' : '';

      const item = document.createElement('div');
      item.className = 'gamepad-item';
      item.textContent = name;
      entry.appendChild(item);

      if (isNonStandard) {
        const mapBtn = document.createElement('button');
        mapBtn.className = 'gamepad-map-btn';
        mapBtn.textContent = 'Map Controller';
        mapBtn.title = 'Define button mapping for this controller';
        mapBtn.addEventListener('click', () => this.#openMapper(index));
        entry.appendChild(mapBtn);
      }

      el.appendChild(entry);
    }
  }

  /**
   * Open the mapping wizard for the given gamepad index.
   *
   * @param {number} index - Gamepad slot index.
   */
  #openMapper(index) {
    const gamepads = navigator.getGamepads();
    const gp = gamepads[index];
    if (!gp) return;

    const mapper = new GamepadMapper(gp, (declaration) => {
      this.#gamepad.applyMapping(index, declaration);
    });
    mapper.show();
  }

  // ── clipboard panel (browser → compositor) ───────────────────────────────────

  #bindClipboardPanel() {
    const { clipboardInput } = this.#els;
    // Auto-send 300 ms after the user stops typing or immediately after paste.
    // Programmatic updates to .value (from #applyClipboard) do not fire 'input',
    // so there is no echo risk.
    clipboardInput.addEventListener('input', () => {
      clearTimeout(this.#clipboardDebounceTimer);
      this.#clipboardDebounceTimer = setTimeout(() => {
        const text = clipboardInput.value;
        if (!text) return;
        this.#client.sendClipboardWrite(text);
      }, 300);
    });
  }

  /**
   * Apply a clipboard_update message from the compositor.
   * Populates the textarea so the user can see and copy the text.
   * Setting .value programmatically does not fire 'input', so there is no
   * echo risk back to the compositor.
   */
  #applyClipboard(msg) {
    if (typeof msg.text !== 'string') return;
    this.#els.clipboardInput.value = msg.text;
  }

  // ── perf toggle ──────────────────────────────────────────────────────────────

  #bindPerfToggle() {
    const { perfToggle, perfCanvas, btnCopyMetrics } = this.#els;
    if (!perfToggle || !perfCanvas) return;
    perfToggle.addEventListener('change', () => {
      const on = perfToggle.checked;
      perfCanvas.classList.toggle('visible', on);
      if (btnCopyMetrics) btnCopyMetrics.style.display = on ? '' : 'none';
      localStorage.setItem('lumen.perfOverlay', on ? '1' : '0');
      const connected = this.#client.state === 'connected';
      if (on && connected) {
        this.#perf.start();
        this.#client.sendMetricsSubscription(true);
      } else {
        this.#perf.stop();
        if (connected) this.#client.sendMetricsSubscription(false);
      }
      // The overlay toggle also drives the profiling sampler when it wasn't
      // already started via ?profile=1.
      if (!this.#profile) {
        this.#profile = new ProfileLogger(this.#client);
      }
      if (on && connected) {
        this.#profile.start();
      } else if (!profileRequested()) {
        this.#profile.stop();
      }
    });

    if (btnCopyMetrics) {
      btnCopyMetrics.addEventListener('click', () => this.#perf.copyMetrics());
    }

    // Wire server metrics into the perf monitor.
    this.#client.onmetrics = (msg) => this.#perf.pushServerMetrics(msg);

    // Restore saved state.
    if (localStorage.getItem('lumen.perfOverlay') === '1') {
      perfToggle.checked = true;
      perfCanvas.classList.add('visible');
      if (btnCopyMetrics) btnCopyMetrics.style.display = '';
      // The monitor itself starts on connect (see #bindClientEvents).
    }
  }

  // ── debug logging toggle ──────────────────────────────────────────────────────

  #bindDebugToggle() {
    const { debugToggle, debugLevel, debugLevelRow } = this.#els;
    if (!debugToggle) return;

    const applyLevel = () => {
      if (debugToggle.checked) {
        logger.setLevel(Number(debugLevel?.value ?? Level.INFO));
      } else {
        logger.setLevel(Level.NONE);
      }
    };

    debugToggle.addEventListener('change', () => {
      const on = debugToggle.checked;
      if (debugLevelRow) debugLevelRow.style.display = on ? '' : 'none';
      localStorage.setItem('lumen.debugLogging', on ? '1' : '0');
      applyLevel();
    });

    debugLevel?.addEventListener('change', () => {
      localStorage.setItem('lumen.debugLevel', debugLevel.value);
      applyLevel();
    });

    // Restore saved state.
    const savedLevel = localStorage.getItem('lumen.debugLevel');
    if (savedLevel && debugLevel) debugLevel.value = savedLevel;
    if (localStorage.getItem('lumen.debugLogging') === '1') {
      debugToggle.checked = true;
      if (debugLevelRow) debugLevelRow.style.display = '';
    }
    applyLevel();
  }

  // ── audio unlock ─────────────────────────────────────────────────────────────

  /** Unmute and play on first user gesture; no-op after first call. */
  #tryUnlockAudio() {
    if (this.#audioUnlocked) return;
    const { video } = this.#els;
    video.muted = false;
    video.play().catch(() => {
      // If play() fails (e.g. srcObject not yet set), leave muted — the next
      // gesture will try again.
      video.muted = true;
      this.#audioUnlocked = false;
    });
    this.#audioUnlocked = true;
  }

  // ── stream settings ───────────────────────────────────────────────────────────

  /** Returns current stream settings preferences from localStorage. */
  #getStreamSettingsOptions() {
    const codec = localStorage.getItem('lumen.codec') || undefined;
    const fpsRaw = localStorage.getItem('lumen.fps');
    const fps = fpsRaw ? parseFloat(fpsRaw) : undefined;
    return { codec, fps };
  }

  /** Populate codec select with server capabilities intersected with browser support. */
  #populateCodecSelect(codecSelect, serverCodecs) {
    const browserCodecs = RTCRtpReceiver.getCapabilities?.('video')?.codecs ?? [];
    const browserMimes = new Set(browserCodecs.map(c => c.mimeType.toLowerCase()));
    const mimeMap = { h264: 'video/h264', h265: 'video/h265', vp9: 'video/vp9', av1: 'video/av1' };
    const labelMap = { h264: 'H.264', h265: 'H.265 (HEVC)', vp9: 'VP9', av1: 'AV1' };

    // Only show codecs both the server supports AND the browser can decode.
    const supported = serverCodecs.filter(c => {
      const mime = mimeMap[c.toLowerCase()];
      return mime && browserMimes.has(mime);
    });

    // If the intersection is empty (e.g. API unavailable), fall back to H.264 only.
    const toShow = supported.length > 0 ? supported : ['h264'];

    codecSelect.innerHTML = '';
    for (const codec of toShow) {
      const opt = document.createElement('option');
      opt.value = codec;
      opt.textContent = labelMap[codec.toLowerCase()] ?? codec.toUpperCase();
      codecSelect.appendChild(opt);
    }
  }

  #bindStreamSettings() {
    const codecSelect   = document.getElementById('stream-codec-select');
    const fpsSelect     = document.getElementById('stream-fps-select');
    const fpsCustom     = document.getElementById('stream-fps-custom');
    if (!codecSelect || !fpsSelect) return;

    // Restore saved preferences.
    const savedCodec = localStorage.getItem('lumen.codec');
    const savedFps   = localStorage.getItem('lumen.fps');

    if (savedFps) {
      const presets = Array.from(fpsSelect.options).map(o => o.value);
      if (presets.includes(savedFps)) {
        fpsSelect.value = savedFps;
      } else {
        fpsSelect.value = 'custom';
        fpsCustom.style.display = '';
        fpsCustom.value = savedFps;
      }
    }

    // Populate codec select once capabilities are available.
    const applyCapabilities = () => {
      const caps = this.#client.capabilities;
      if (!caps) return;
      this.#populateCodecSelect(codecSelect, caps.codecs ?? ['h264']);
      // Apply saved codec preference or fall back to server current.
      const target = savedCodec ?? caps.currentCodec;
      if (target) {
        const opt = Array.from(codecSelect.options).find(o => o.value === target);
        if (opt) codecSelect.value = target;
      }
      // Reflect current server FPS in the select if no saved preference.
      if (!savedFps && caps.fps) {
        const fpsStr = String(caps.fps);
        const opt = Array.from(fpsSelect.options).find(o => o.value === fpsStr);
        if (opt) fpsSelect.value = fpsStr;
      }
    };

    // Populate (or repopulate) codec select whenever capabilities arrive.
    // capabilitieschanged fires on every connect after /api/config is fetched.
    // settingsapplied fires when the server acknowledges a codec/fps change.
    this.#client.addEventListener('capabilitieschanged', applyCapabilities);
    this.#client.addEventListener('settingsapplied', applyCapabilities);
    // Also try immediately in case this is a re-bind after a page navigation.
    applyCapabilities();

    // Settings stay editable while connected: a change is persisted and sent
    // to the server immediately, which reinitializes the encoder (and, under
    // the WS fallback, reconfigures the client decoder on `settings_applied`).
    const sendIfConnected = () => {
      if (this.#client.state !== 'connected') return;
      this.#client.sendRequestSettings({ codec: codecSelect.value });
    };

    // Persist codec selection.
    codecSelect.addEventListener('change', () => {
      localStorage.setItem('lumen.codec', codecSelect.value);
      sendIfConnected();
    });

    // FPS select: show/hide custom input.
    fpsSelect.addEventListener('change', () => {
      const isCustom = fpsSelect.value === 'custom';
      fpsCustom.style.display = isCustom ? '' : 'none';
      if (!isCustom) {
        localStorage.setItem('lumen.fps', fpsSelect.value);
        if (this.#client.state === 'connected') {
          this.#client.sendRequestSettings({ fps: parseFloat(fpsSelect.value) });
        }
      }
    });

    fpsCustom.addEventListener('change', () => {
      const v = parseFloat(fpsCustom.value);
      if (v >= 1 && v <= 240) {
        localStorage.setItem('lumen.fps', String(v));
        if (this.#client.state === 'connected') {
          this.#client.sendRequestSettings({ fps: v });
        }
      }
    });
  }
}
