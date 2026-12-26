/**
 * WebSocket fallback media transport.
 *
 * Used when WebRTC ICE fails (hostile network, no TURN). The server exposes
 * a binary WebSocket at `/ws/stream/{id}` carrying the same Annex-B H.264 /
 * Opus stream that WebRTC would deliver as RTP; this module decodes the wire
 * framing, feeds video frames to a WebCodecs `VideoDecoder`, and plays audio
 * through WebAudio.
 *
 * Wire format (mirrors `lumen_webrtc::ws_session`):
 *   [kind: u8][pts_ms: u32 BE][payload]
 *   kind: 1 = video keyframe, 2 = video delta, 3 = Opus audio packet
 *
 * Video rendering uses `VideoFrameRenderer` when available (Chrome/Edge),
 * which draws decoded frames straight into a canvas — no MSE muxing needed.
 */

import { logger } from './lumen-debug.mjs';
const log = logger.forSubsystem('ws-media');

/** Frame kind bytes, matching the Rust `FrameKind` enum. */
export const FRAME_VIDEO_KEY  = 1;
export const FRAME_VIDEO_DELTA = 2;
export const FRAME_AUDIO_OPUS = 3;

/**
 * Decode one complete WebSocket binary message into a media event.
 * Returns null for malformed frames (unknown kind, truncated header).
 *
 * @param {ArrayBuffer|Uint8Array} data
 * @returns {{ kind: number, ptsMs: number, payload: Uint8Array } | null}
 */
export function decodeFrame(data) {
  const bytes = data instanceof Uint8Array ? data : new Uint8Array(data);
  if (bytes.length < 5) return null;
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const kind = view.getUint8(0);
  const ptsMs = view.getUint32(1);
  if (kind !== FRAME_VIDEO_KEY && kind !== FRAME_VIDEO_DELTA && kind !== FRAME_AUDIO_OPUS) {
    return null;
  }
  return { kind, ptsMs, payload: bytes.slice(5) };
}

/**
 * Maps Lumen codec names to WebCodecs decoder configs.
 *
 * The server sends Annex-B with in-band SPS/PPS (H.264/H.265) or raw
 * bitstreams (VP9/AV1). WebCodecs accepts Annex-B directly for H.264/H.265
 * when no `description` is given; VP9/AV1 use their raw formats natively.
 *
 * @param {string} codec - Lumen codec name (h264, h265/hevc, vp9, av1).
 * @returns {{ codec: string, mimeType: string } | null}
 */
export function webcodecsConfig(codec) {
  switch ((codec ?? '').toLowerCase()) {
    case 'h264': return { codec: 'avc1.42E01E', mimeType: 'video/mp4; codecs="avc1.42E01E"' };
    case 'hevc': case 'h265': return { codec: 'hvc1.1.6.L93.B0', mimeType: 'video/mp4; codecs="hvc1.1.6.L93.B0"' };
    // VP9 over raw Annex-B-style packets is not what WebCodecs expects (it
    // wants a VP9-in-WebM/Ogg stream); the string used to say "vp8", which
    // would misconfigure the decoder. Refuse until real VP9 support lands.
    case 'vp9':  return null;
    case 'av1':  return { codec: 'av01.0.04M.08', mimeType: 'video/mp4; codecs="av01.0.04M.08"' };
    default:     return null;
  }
}

/**
 * Owns the media WebSocket for one fallback session.
 *
 * Events dispatched (on this EventTarget):
 *   - `frame`   { kind, ptsMs, payload }  — every decoded media frame
 *   - `closed`  — socket closed or errored
 */
export class WsMediaTransport extends EventTarget {
  #socket = null;
  #closed = false;

  /** The underlying WebSocket, for tests. */
  get socket() { return this.#socket; }

  /**
   * Connect to the stream endpoint.
   * @param {string} url - e.g. `/ws/stream/<id>` (relative) or absolute ws(s) URL.
   * @returns {Promise<void>} resolves once the socket is open.
   */
  async connect(url) {
    const full = url.startsWith('ws') ? url
      : `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}${url}`;
    log.info('stream', `Opening WS media stream: ${full}`);
    this.#socket = new WebSocket(full);
    this.#socket.binaryType = 'arraybuffer';
    await new Promise((resolve, reject) => {
      this.#socket.addEventListener('open', () => resolve(), { once: true });
      this.#socket.addEventListener('error', () => reject(new Error('ws stream error')), { once: true });
    });
    this.#socket.onmessage = (evt) => {
      // Control-plane JSON arrives as text frames; media as binary.
      if (typeof evt.data === 'string') {
        try {
          this.dispatchEvent(new CustomEvent('control', { detail: JSON.parse(evt.data) }));
        } catch (err) {
          log.warn('stream', 'Dropping unparseable control message:', err);
        }
        return;
      }
      const frame = decodeFrame(evt.data);
      if (!frame) {
        log.warn('stream', 'Dropping malformed frame');
        return;
      }
      this.dispatchEvent(new CustomEvent('frame', { detail: frame }));
    };
    this.#socket.onclose = () => {
      if (this.#closed) return;
      this.#closed = true;
      this.dispatchEvent(new CustomEvent('closed'));
    };
    this.#socket.onerror = () => {
      if (this.#closed) return;
      this.#closed = true;
      this.dispatchEvent(new CustomEvent('closed'));
    };
  }

  /** Send a JSON control/input message to the server. */
  send(obj) {
    if (this.#socket?.readyState === WebSocket.OPEN) {
      this.#socket.send(typeof obj === 'string' ? obj : JSON.stringify(obj));
    }
  }

  /** Close the socket and stop emitting events. */
  close() {
    this.#closed = true;
    this.#socket?.close();
    this.#socket = null;
  }
}
