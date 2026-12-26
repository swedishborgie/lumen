# WebSocket transport fallback — feasibility investigation

Date: 2026-10-05 (investigation, no code changes)

## Question

WebRTC is the only transport today. It needs ICE, and in hostile networks that
means TURN. Could we add a WebSocket-based fallback media transport while
reusing as much of the existing signaling infrastructure as possible —
possibly by abstracting the transport layer?

## Verdict

**Feasible.** The architecture already separates everything from the wire:
encoded frames arrive on a `tokio::broadcast`, input arrives as typed
`InputEvent`s, and control messages are plain JSON over the signaling socket.
A WebSocket session is essentially "another consumer of the same fan-out".

The main design decision is *where* to abstract. Full transport abstraction
(a trait implemented by both str0m and a WS backend) touches every hot-path
consumer and buys little, because the two transports share almost nothing
(SDP/ICE/RTP/NACK vs. a single ordered TCP stream). The pragmatic split:

- **Reuse unchanged**: signaling endpoint, auth, origin checks, `/api/config`,
  all control-plane messages (resize, spaces, metrics subscription, codec/FPS
  settings), cursor/clipboard JSON payloads, `InputEvent` wire format, keyframe
  flag, peer count.
- **Abstract narrowly**: the session container in `lumen-webrtc::manager`
  (fan-out calls `push_video`/`push_audio`/`drain_input_events`), so the
  fan-out and input-pump tasks don't care which transport a session uses.
- **Duplicate nothing**: media framing is the only genuinely new code.

## What exists today

| Concern | Location | Reusable for WS? |
|---|---|---|
| Signaling socket, auth, origin check, 1-permit desktop viewer | `lumen-web/src/signaling.rs` `ws_handler`, `desktop_access.rs` | Yes — same route |
| Server config (ICE list, capabilities, spaces) | `/api/config` `config_handler` | Yes — add transport hints |
| Control messages (`resize`, `get_spaces`, `metrics_subscription`, `request_settings`) | `ClientMessage`/`ServerMessage` enums | Yes, unchanged |
| Encoded video fan-out | `src/tasks.rs::spawn_video_fanout` over `broadcast::Sender<Arc<EncodedFrame>>` | Yes — subscribe stays, delivery is abstracted |
| Audio fan-out | `spawn_audio_fanout` (`OpusPacket { data, pts_samples }`) | Yes |
| Cursor/clipboard replay + JSON payloads | `last_cursor_json` / `last_clipboard_json`, `cursor_event_to_json` | Yes — DC messages become WS binary frames |
| Input events | `InputEvent` enum in `lumen-compositor`, parsed from DC JSON in `session.rs::drive` | Yes — identical JSON, over WS |
| Keyframe forcing | `keyframe_flag: Arc<AtomicBool>` + encoder loop | Yes |
| Peer-count gating | `SessionManager::peer_count` | Mostly (see §Peer count) |
| Session lifecycle on disconnect (immediate removal, key-release synthesis) | `handle_socket` cleanup, `take_pressed_keys` | Same pattern |

## Why abstraction is cheaper than it looks

The fan-out tasks only call three methods per session: `push_video`,
`push_audio`, `drain_input_events` (plus `is_dc_open` gating in cursor/
clipboard fan-out and `push_dc_message`). A small enum or trait over those
methods lets both transports coexist. `SessionManager` currently stores
`Arc<Mutex<WebRtcSession>>`; generalize it to store a transport handle.

## Proposed design

### 1. Transport selection (browser-driven, server-agnostic)

Add to `/api/config`: `"transports": ["webrtc", "websocket"]`. The client
tries WebRTC first; on ICE `failed`/timeout (or via an explicit UI toggle),
it switches to the WS transport without a page reload. Signaling is already
persistent — no reconnect needed, just a new session message:

```jsonc
{ "type": "ws_transport" }   // client asks server to open a media WS session
```

Server answers `{ "type": "ws_transport_ready", "stream_url": "/ws/stream/<id>" }`
or simply reuses the same socket (simpler, see §Framing below).

### 2. New endpoint or multiplexed frames?

Two options:

- **(a) Separate `/ws/stream/{id}` binary WebSocket** — clean separation of
  control (JSON text on `/ws/signal`) and media (binary frames). The signaling
  socket stays exactly as it is today; a new `stream_handler` takes the session
  id, registers a `WsSession`, and streams. Recommended: keeps the existing
  hot loop untouched and binary framing simple.
- **(b) Multiplex on `/ws/signal`** — add message-type prefixes so video/audio
  share the text socket. Fewer moving parts but mixes high-rate binary with
  control JSON and complicates backpressure. Not recommended.

### 3. Media framing over WS (the only new protocol code)

`EncodedFrame` is already Annex-B H.264/H.265/VP9/AV1 (`data`, `pts_ms`,
`is_keyframe`, `codec`). Browser playback options, in order of preference:

1. **WebCodecs + `<video>` via MSE**: send a small header frame (SPS/PPS are
   in-band already for H.264 Annex-B) and feed NAL units to a
   `VideoDecoder`, render with `VideoFrameRenderer` / MP4 muxer. Works with
   hardware decode, low latency (~1–2 frames), no RTP needed.
2. **MSE SourceBuffer**: wrap Annex-B in fragmented MP4 server-side — more
   server work (muxing), higher latency. Fallback only.

Binary frame envelope (tiny): `[u8 kind][u32 pts_ms][payload]`, kinds:
`VIDEO_KEY`, `VIDEO_DELTA`, `AUDIO_OPUS`. Audio is just Opus packets played
through WebAudio (`AudioContext.decodeAudioData` per packet works for Opus at
48k; or feed a MediaSource audio buffer).

Note: over TCP, congestion = head-of-line blocking. Mitigations already in
place help: encoder GOP/resize keyframe flags exist; add a "send only from
latest keyframe" drop policy when the WS send buffer grows (drop deltas until
next keyframe — cheap, since `is_keyframe` is on every frame).

### 4. Server side changes

- `crates/lumen-webrtc/src/manager.rs`: introduce
  `enum SessionHandle { WebRtc(Arc<Mutex<WebRtcSession>>), Ws(Arc<Mutex<WsSession>>) }`
  (or a trait object if we want pluggability — enum is simpler and matches
  the "two transports, fixed" reality). Fan-out tasks (`src/tasks.rs`) switch
  on it. Peer-count stays shared: `WsSession` registration increments the same
  `Arc<AtomicUsize>` (remove_session decrements), so encoder gating works
  unchanged.
- New `crates/lumen-webrtc/src/ws_session.rs` (or a new small crate — but
  crates are intentionally decoupled; putting it in `lumen-webrtc` is fine
  since it's the "media session" crate): owns the axum `WebSocket`, send queue
  with drop-on-backpressure policy, keyframe request flag set by server when
  client requests one (`{ type: "keyframe" }` control message — mirrors
  str0m's `KeyframeRequest`), pressed-keys tracking for key-release synthesis
  (copy from `WebRtcSession`).
- `signaling.rs`: handle `WsTransport { }` client message → create a
  `WsSession` in the manager, hand back the stream URL/token. Stream endpoint
  authenticates with the same origin/auth middleware stack as `/ws/signal`.

### 5. Client side changes (`web/lumen-client.mjs`)

- Keep everything: signaling WS, `/api/config`, input sending (route to either
  DC or WS media socket behind a small `Transport` shim), cursor/clipboard
  handling (DC `onmessage` and WS binary handler both dispatch the same JSON).
- New `WsMediaTransport`: opens the stream socket, decodes video via WebCodecs,
  plays audio, renders into the existing video element. The `#stream` MediaStream
  currently feeds `<video>`; for WebCodecs we need either a canvas renderer or an
  MSE-backed MediaStream — pick one and gate UI on it.
- Fallback trigger: `onconnectionstatechange === 'failed'` (already wired in
  `disconnect`) → attempt WS transport once before giving up.

### 6. Things that do NOT carry over

- ICE/TURN, SDP, bandwidth estimation, RTCP feedback (PLI/NACK), jitter buffer,
  FEC. The WS path has none of these; TCP retransmits instead. Expect higher
  latency (~50–150 ms more) and stall-on-loss behavior — acceptable for a
  fallback, and it's exactly the case TURN relay would otherwise cover.
- `peer_count == 0` skip-encoding stays valid; resize keyframe forcing stays
  valid (`resize_tx` is transport-independent).

## Peer count caveat

`SessionManager::create_session` increments peer_count; the WS path must do
the same at stream-open (not at signaling time) so we don't encode for a
client that never opens the media socket. Remove on stream close.

**Implemented as of the cleanup pass:** `ws_transport` negotiation registers
the session as `SessionHandle::WsPending` (no peer-count increment). The
`/ws/stream/{id}` handler claims it (`claim_ws_session`) only after validating
a single-use `?token=*** minted on the signaling socket — tokens are required
because browsers cannot attach auth headers to a WebSocket handshake, and the
session UUID alone should not be the only secret. Tokens are consumed on use,
so a leaked URL cannot reconnect. Sessions still unclaimed after
`WS_PENDING_SESSION_TTL` (60 s) are reaped by a background task in
`WebServer::run`, keeping `peer_count` honest.

## Effort estimate

- `SessionHandle` refactor in manager + fan-out tasks: ~1 day, mechanical.
- `WsSession` + framing + backpressure policy: 2–3 days.
- Browser WebCodecs transport + fallback trigger + UI shim: 2–3 days.
- Testing (both render paths per AGENTS.md; GPU path emits same Annex-B): 1–2 days.

Total: roughly a week of focused work. Risk areas: browser WebCodecs support
matrix (Chrome/Edge yes, Firefox partial — gate with `VideoDecoder.isConfigSupported`),
and TCP head-of-line behavior under loss.

## Recommendation

Go for it, but scope it as **fallback, not parallel transport**: one extra
binary WS endpoint reusing all existing control-plane machinery, a thin
session-handle enum in the manager, and a WebCodecs client path with an
explicit "WebRTC failed → retry over WebSocket" flow. Do not build a generic
transport trait until a third transport actually exists.
