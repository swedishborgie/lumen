# lumen-webrtc

**Crate**: `crates/lumen-webrtc`

`lumen-webrtc` manages browser peer sessions over two transports: WebRTC (SDP negotiation, ICE connectivity, SRTP media delivery, data channel) and a WebSocket fallback (framed media over a binary socket) used when ICE fails or is disabled. Both are exposed through one `SessionHandle` interface so the rest of the pipeline never cares which wire a session uses.

## Responsibilities

- Accept SDP offers from browsers and produce SDP answers
- Perform ICE candidate gathering and connectivity checks
- Deliver H.264 video and Opus audio over SRTP/RTP (WebRTC) or framed binary messages (WebSocket fallback)
- Receive input events from browsers via WebRTC data channels or WebSocket text frames
- Manage multiple concurrent peer sessions across both transports
- Expose peer count for encoder optimization

## Public API

### `SessionManager`

A cheaply cloneable (`Arc` internally) manager for all active peer sessions.

```rust
pub struct SessionManager { ... }  // Clone (Arc)

impl SessionManager {
    pub fn new(config: SessionConfig) -> Arc<Self>;

    // ── WebRTC sessions ─────────────────────────────────────────────

    // Create a new session from an SDP offer; returns (session_id, answer_sdp)
    pub async fn create_session(&self, offer_sdp: &str) -> Result<(SessionId, String)>;

    // ── WebSocket fallback sessions ─────────────────────────────────

    // Create a pending WS session (no peer-count increment until claimed).
    // The caller (lumen-web) mints a stream token and returns it to the
    // browser with the media URL.
    pub async fn create_ws_session(&self) -> (SessionId, Arc<WsSession>);

    // Claim a pending WS session once its /ws/stream/{id} socket opens;
    // increments peer_count. Returns None if unknown or already claimed.
    pub async fn claim_ws_session(&self, id: &SessionId) -> Option<Arc<WsSession>>;

    // Drop WS sessions still unclaimed after `ttl` (reaper task in lumen-web).
    pub async fn expire_pending(&self, ttl: Duration) -> Vec<SessionId>;

    // ── Shared ──────────────────────────────────────────────────────

    // Transport-agnostic handle for either session kind.
    pub async fn get_session(&self, id: &SessionId) -> Option<SessionHandle>;

    // True if any session exists (WebRTC or WS, including pending WS).
    // Gates transport-independent features like spaces on the signaling socket.
    pub async fn has_session(&self) -> bool;

    // Remove a session by ID, decrementing the peer count. Called by the
    // per-session drive task in lumen-web when drive() returns SessionState::Closed.
    pub async fn remove_session(&self, id: &SessionId);

    pub async fn all_sessions(&self) -> Vec<SessionHandle>;

    // Send a control message (cursor/clipboard JSON) to all connected peers
    pub async fn broadcast_control_message(&self, data: Vec<u8>);

    // Lock-free peer count for encoder optimization
    pub fn peer_count(&self) -> Arc<AtomicUsize>;
}
```

### `SessionHandle`

Transport-agnostic view of a peer session. Fan-out tasks (video, audio, cursor,
clipboard) and the input pump only ever see this type, so they work identically
for WebRTC and WebSocket sessions.

```rust
pub enum SessionHandle {
    WebRtc(Arc<Mutex<WebRtcSession>>),
    WsPending(Arc<WsSession>),  // negotiated, media socket not yet open
    Ws(Arc<WsSession>),         // media socket open and streaming
}

impl SessionHandle {
    pub async fn push_video(&self, frame: &EncodedFrame) -> bool;   // false = dropped (backpressure)
    pub async fn push_audio(&self, packet: &OpusPacket);
    pub async fn push_control_message(&self, data: Vec<u8>);
    pub async fn drain_input_events(&self) -> Vec<InputEvent>;
    pub async fn take_pressed_keys(&self) -> Vec<InputEvent>;       // key-release synthesis on loss
    pub fn transport(&self) -> &'static str;                        // "webrtc" | "websocket"
}
```

### `WsSession` (WebSocket fallback)

A WebSocket peer session. Media and input share one binary/text socket;
control messages ride as text frames. See [WebSocket Fallback Sessions](#websocket-fallback-sessions) below for the wire format and backpressure policy.

### `WebRtcSession`

Represents a single browser peer connection. Constructed by `SessionManager::create_session()`.

```rust
pub struct WebRtcSession { ... }

impl WebRtcSession {
    pub async fn new(config: SessionConfig, offer_sdp: &str) -> Result<(Self, String)>;

    // Push media to this peer
    pub fn push_video(&mut self, frame: &EncodedFrame) -> Result<()>;
    pub fn push_audio(&mut self, packet: &OpusPacket) -> Result<()>;

    // Send a data channel message to this peer
    pub fn push_dc_message(&mut self, data: Vec<u8>);

    // Drain queued input events received from the browser
    pub fn drain_input_events(&mut self) -> Vec<InputEvent>;

    // Add a trickle ICE candidate from the browser
    pub fn add_remote_candidate(&mut self, candidate_str: &str) -> Result<()>;

    // Main drive loop; must be called frequently
    pub async fn drive(&mut self) -> Result<SessionState>;

    pub fn is_dc_open(&self) -> bool;
}
```

### `SessionId`

```rust
pub struct SessionId(pub String);

impl SessionId {
    pub fn new() -> Self;  // Generates a UUID v4 string
}
```

### `SessionConfig`

```rust
pub struct SessionConfig {
    pub bind_addr: SocketAddr,           // UDP socket bind address for ICE/media
    pub turn: Option<TurnClientConfig>,  // Optional embedded TURN client
}
```

### `TurnClientConfig`

Configuration for connecting to the embedded TURN server as a client. When present, each session allocates a relay address on the TURN server so browsers behind NAT can reach lumen's media endpoint.

```rust
pub struct TurnClientConfig {
    pub server_addr: SocketAddr,  // TURN server address (e.g. 127.0.0.1:3478)
    pub username: String,
    pub password: String,
    pub relay_ip: IpAddr,         // External IP advertised by the TURN server
}
```

## Internal Implementation

### str0m Integration

Each `WebRtcSession` wraps a `str0m::Rtc` instance and a non-blocking UDP socket. `str0m` is a pure-Rust WebRTC stack that handles:

- SDP offer/answer parsing and generation
- ICE agent (STUN/TURN connectivity checks, candidate gathering)
- DTLS handshake
- SRTP key derivation and media encryption/decryption
- RTP packetization and sequence numbering

### Session Drive Loop

The `drive()` method is the session's heartbeat. It must be called in a tight loop (typically every few milliseconds) to keep the WebRTC state machine progressing.

```mermaid
flowchart TD
    Poll["Poll UDP socket\nfor incoming packets"]
    Process["Pass packet to str0m\n(ICE / DTLS / SRTP demux)"]
    Events["Process str0m Events"]
    DC["Data channel open?\nReplay cursor + clipboard state"]
    Input["Collect InputEvents from data channel\nfor drain_input_events()"]
    Media["Send pending video/audio RTP packets"]
    State["Return SessionState"]

    Poll --> Process --> Events --> DC --> Input --> Media --> State
    State -->|"loop"| Poll
```

### RTP Media Delivery

**Video (H.264, RFC 6184)**:

- Receives `EncodedFrame` with Annex-B H.264 data
- Converts PTS from milliseconds to 90 kHz RTP clock
- str0m packetizes NAL units into RTP packets and fragments large NALs per RFC 6184

**Audio (Opus, RFC 7587)**:

- Receives `OpusPacket` with encoded Opus bitstream
- `pts_samples` used directly as the RTP timestamp (48 kHz clock)
- Each Opus packet becomes one RTP packet

### ICE Candidate Gathering

On session creation, str0m gathers:

- **Loopback candidates** (`127.0.0.1`) — for same-machine connections
- **LAN candidates** — detected from local network interfaces

Trickle ICE candidates received from the browser via WebSocket are forwarded to the session via `add_remote_candidate()`.

### Data Channel Messages

The data channel (named `"input"`) carries JSON messages in both directions.
The same schemas travel over the WebSocket fallback's text frames — see
[WebSocket Fallback Sessions](#websocket-fallback-sessions).

**Browser → Server** (input events):

```json
{ "type": "keyboard_key",    "scancode": 30, "state": 1 }
{ "type": "pointer_motion",  "x": 640.0, "y": 400.0 }
{ "type": "pointer_button",  "btn": 272, "state": 1 }
{ "type": "pointer_axis",    "x": 0.0, "y": -3.0 }
{ "type": "clipboard_write", "text": "Hello, compositor!" }
```

**Server → Browser** (cursor and clipboard):

```json
{ "type": "cursor_update",    "kind": "image", "width": 24, "height": 24,
  "hotspot_x": 0, "hotspot_y": 0, "data": "<base64 RGBA>" }
{ "type": "cursor_update",    "kind": "default" }
{ "type": "cursor_update",    "kind": "hidden" }
{ "type": "clipboard_update", "text": "Hello, world!" }
```

## WebSocket Fallback Sessions

When ICE fails (or the server runs `--ws-default`), the browser negotiates a
WebSocket session instead of a peer connection. `WsSession` implements the same
fan-out surface as `WebRtcSession` behind `SessionHandle`.

### Wire format (`/ws/stream/{id}`)

**Binary frames (server → client)** — one media frame per message, no framing
layer needed because WebSocket preserves message boundaries:

```
byte 0:     kind    (1 = video keyframe, 2 = video delta, 3 = Opus audio)
bytes 1..5: pts_ms  (u32 big-endian; wraps after ~49.7 days of streaming)
bytes 5..:  payload (Annex-B H.264 access unit, or one complete Opus packet)
```

**Text frames (client → server)** — JSON input events (same schema as the WebRTC
data channel) plus `{"type":"keyframe_request"}` (intercepted by the stream
task to force a keyframe; everything else is parsed as an input event).
Control-plane messages (cursor, clipboard) arrive as **text frames** from the
server — same JSON schema as data-channel messages — and the client routes them
through the same `dcmessage` event the WebRTC data channel uses, so the UI needs
no fallback-specific handling.

### Backpressure policy

Each session has one bounded outbound queue (`MAX_QUEUE_MESSAGES = 64`, a few MB
even at ~100 KB/keyframes). When it fills, **only keyframes may push through**:
delta frames and audio packets are dropped (enqueue returns `false`) until the
next keyframe evicts old entries. Dropped video is reported to the fan-out task
via `push_video() -> false`, which sets the shared keyframe flag so the next
frame is a keyframe and the peer can resync. Over TCP a full send buffer means
the network cannot keep up; dropping deltas is strictly better than stalling
the whole stream on head-of-line blocking. This favors liveness over
completeness: a slow consumer sees a brief freeze then a resync, never
unbounded memory growth.

### Peer-count semantics

A WS session is registered as `WsPending` on negotiation and does **not**
increment `peer_count` until `claim_ws_session()` runs when the media socket
opens. The encoder therefore never encodes for a client that negotiated but
never connected. Unclaimed sessions are reaped after `WS_PENDING_SESSION_TTL`
(60 s, owned by lumen-web). After claiming, the session behaves like any other
peer: keyframes forced on connect and resize, cursor + clipboard replayed at
stream open.

## Design Notes

- **`drive()` loop isolation**: Each session has its own async task calling `drive()` in a tight loop. The main application spawns this per-session task in `lumen-web`'s signaling handler. WebSocket sessions are driven by a dedicated stream task instead (no str0m state machine to advance).
- **Lock-free peer count**: `peer_count()` returns an `Arc<AtomicUsize>` that is incremented/decremented as sessions are created and destroyed (WS sessions at claim time, not negotiation). The encoder polls this to skip encoding when no peers are connected.
- **`drain_input_events()`**: The drive loop buffers input events received on the data channel. The input forwarding task calls `drain_input_events()` on each drive iteration and forwards them to the compositor, decoupling WebRTC event processing from compositor thread coordination.
- **str0m is sync**: `str0m`'s `Rtc` type is not async. The UDP socket is set to non-blocking mode, and `drive()` uses `tokio::net::UdpSocket` in a non-blocking fashion to integrate cleanly with the Tokio runtime.

## SSH transport

With `--ssh`, session UDP sockets bind to loopback, avoiding public-route probing. The browser uses relay-only ICE and reaches the embedded TURN server through forwarded TCP. Lumen's internal TURN client and relay candidates remain UDP. Outbound str0m transmissions use the selected local source address to choose between the relay and host socket, including the first ICE connectivity check.

A session-owned relay guard aborts the bridge tasks, stops allocation refresh, and closes the internal TURN client when the session ends or SDP negotiation fails. This prevents reconnects from retaining relay ports.

See [SSH forwarding](../ssh-forwarding.md) for deployment and verification.
