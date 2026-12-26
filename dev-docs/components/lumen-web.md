# lumen-web

**Crate**: `crates/lumen-web`

`lumen-web` is the HTTP and WebSocket server. It serves the browser client assets, handles WebRTC signaling, routes input events, and coordinates the browser-facing side of media flow.

## Responsibilities

- Serve the static browser client (HTML, JS, CSS) over HTTP
- Accept WebSocket connections for WebRTC signaling
- Broker SDP offer/answer exchange and ICE candidate trickle
- Spawn and manage per-session drive tasks
- Forward input events from the browser to the compositor
- Relay resize requests from the browser to the resize coordinator
- Cache the latest cursor and clipboard state for replaying to new connections

## Public API

### `WebServer`

```rust
pub struct WebServer { ... }

impl WebServer {
    pub fn new(config: WebServerConfig) -> Self;
    pub async fn run(self) -> Result<()>;  // Starts the Axum HTTP server
}
```

### `AuthConfig`

```rust
pub enum AuthConfig {
    /// No authentication — open access (default).
    None,
    /// HTTP Basic authentication validated against the system PAM.
    Basic,
    /// Bearer token (preshared key) authentication.
    Bearer {
        /// The expected token value. Every request must supply
        /// `Authorization: Bearer <token>` with this exact value.
        token: String,
    },
    /// OpenID Connect OAuth2 authorization code flow with PKCE.
    OAuth2 {
        issuer_url: String,
        client_id: String,
        client_secret: String,
        redirect_uri: String,
        expected_subject: String,
    },
}
```

### `WebServerConfig`

```rust
pub struct WebServerConfig {
    pub bind_addr: SocketAddr,
    pub session_manager: Arc<SessionManager>,
    pub input_tx: mpsc::Sender<InputEvent>,              // → compositor input forwarding task
    pub keyframe_flag: Arc<AtomicBool>,                  // → encoder: force keyframe
    pub last_cursor_json: Arc<Mutex<Option<Vec<u8>>>>,   // cached cursor state
    pub last_clipboard_json: Arc<Mutex<Option<Vec<u8>>>>, // cached clipboard state
    pub resize_tx: mpsc::Sender<(u32, u32)>,             // → resize coordinator task
    pub auth: AuthConfig,
    pub api_token: Option<String>,                       // preshared bearer token admitted in addition to auth
    pub ice_servers: Vec<IceServerConfig>,               // ICE server list sent to browser via /api/config
    pub ice_relay_only: bool,                            // restrict browser to TURN relay (SSH forwarding)
    pub ws_default: bool,                               // WebSocket-only mode (--ws-default): reject SDP offers
    pub desktop_access: Option<DesktopAccess>,          // trusted-origin + single-viewer enforcement
    pub spaces: Option<mpsc::Sender<WorkspaceRequest>>, // workspace commands, if the desktop supports them
    pub hostname: String,                               // shown in browser tab title / PWA name
    pub shutdown_signal: Option<oneshot::Receiver<()>>, // optional graceful-shutdown signal
    pub tls_cert: Option<PathBuf>,                      // PEM TLS certificate chain; HTTPS when both tls_cert and tls_key are set
    pub tls_key: Option<PathBuf>,                       // PEM TLS private key; must be provided with tls_cert
}
```

### `IceServerConfig`

```rust
pub struct IceServerConfig {
    pub urls: String,
    pub username: Option<String>,   // omitted if None
    pub credential: Option<String>, // omitted if None
}
```

ICE server descriptor sent to the browser via `/api/config`. STUN entries have only `urls`; TURN entries also include `username` and `credential`.

## HTTP Routes

| Route                | Handler                    | Description                                                     |
| -------------------- | -------------------------- | --------------------------------------------------------------- |
| `GET /ws/signal`     | `ws_handler`               | WebSocket upgrade for signaling (WebRTC SDP/ICE, or `ws_transport` negotiation) |
| `GET /ws/stream/{id}` | `ws_stream_handler`       | Binary media socket for a claimed WebSocket fallback session; gated by a single-use `?token=` |
| `GET /api/config`    | `config_handler`           | Returns ICE server configuration + available transports as JSON for the browser client |
| `GET /auth/callback` | `oauth2::callback_handler` | OIDC authorization code callback _(OAuth2 mode only)_           |
| `GET /*`             | Static file server         | Serves embedded browser client assets (HTML/JS/CSS)             |

CORS and request tracing middleware are applied to all routes via `tower-http`.

## Authentication

Authentication mode is selected at startup via [`AuthConfig`](#authconfig) and applies to **all routes** including the WebSocket endpoint and static files.

### None (default)

No authentication. Identical to the original behaviour. The server is open to any client that can reach the bind address.

### Basic

The browser presents its native username/password dialog (HTTP Basic, RFC 7617). On each request:

1. The `Authorization: Basic <base64(user:password)>` header is decoded.
2. The submitted username is compared to the OS user running the lumen process (`$USER` / `$LOGNAME`). Mismatches are rejected immediately.
3. The password is validated via the system PAM `login` service using the [`pam`](https://docs.rs/pam) crate on a `spawn_blocking` thread (PAM is a blocking C library).
4. On failure the server returns `401 Unauthorized` with a `WWW-Authenticate: Basic realm="Lumen"` header, causing the browser to re-prompt.

**Requires**: `libpam-devel` (or equivalent) at build time and a working PAM `login` stack at runtime.

### Bearer

Every request must include an `Authorization: Bearer <token>` header whose value matches the `--auth-bearer-token` / `LUMEN_AUTH_BEARER_TOKEN` configuration value. The comparison is constant-time to prevent timing attacks.

This mode is intended for use behind a reverse proxy or in automated environments where injecting a static header is straightforward. Requests that omit the header or supply an incorrect token receive `401 Unauthorized` with a `WWW-Authenticate: Bearer realm="Lumen"` header.

### OAuth2 (OIDC)

A standard OpenID Connect authorization code flow with PKCE:

```
Browser ──(unauthenticated request)──► Middleware
                                           │
                                           ▼ redirect to provider
Provider ──(code, state)──► GET /auth/callback
                                           │
                                    exchange code
                                    validate ID token
                                    check sub claim
                                           │
                                    set session cookie
                                           │
                                           ▼
                                    redirect to /
```

1. **Unauthenticated request** — middleware generates a PKCE challenge and state nonce, stores them in an in-memory session keyed by a UUID cookie (`lumen_session`), and redirects the browser to the OIDC provider's authorization endpoint.
2. **Provider callback** — the provider redirects to `GET /auth/callback?code=…&state=…`. The handler:
   - Retrieves the PKCE verifier, nonce, and CSRF token from the session store.
   - Verifies the `state` parameter against the stored CSRF token.
   - Exchanges the authorization code for tokens via the token endpoint.
   - Validates the ID token signature using the provider's JWKS (handled by `openidconnect`).
   - Compares the `sub` claim to `expected_subject`; denies access if they differ.
   - Marks the session as authenticated and redirects to `/`.
3. **Subsequent requests** — the session cookie is checked; authenticated sessions pass through immediately.

Sessions are held in an in-memory `HashMap` protected by `RwLock`. They are not persisted — restarting lumen will require re-authentication.

**Configuration fields** (`AuthConfig::OAuth2`):

| Field              | Description                                                                                       |
| ------------------ | ------------------------------------------------------------------------------------------------- |
| `issuer_url`       | OIDC issuer base URL (discovery doc fetched from `{issuer_url}/.well-known/openid-configuration`) |
| `client_id`        | OAuth2 client ID registered with the provider                                                     |
| `client_secret`    | OAuth2 client secret                                                                              |
| `redirect_uri`     | Full callback URL registered with the provider, e.g. `http://localhost:8080/auth/callback`        |
| `expected_subject` | Expected `sub` claim value in the ID token; anyone else is denied                                 |

## WebSocket Signaling Protocol

### Client → Server

```json
{ "type": "offer",        "sdp": "<SDP string>" }
{ "type": "candidate",    "candidate": "<candidate string>", "sdp_mid": "0", "sdp_m_line_index": 0 }
{ "type": "resize",       "width": 1920, "height": 1080 }
{ "type": "ws_transport", "replace": true }
```

`ws_transport` asks for a WebSocket fallback session instead of a WebRTC peer
connection (used when ICE fails, or as the only option on `--ws-default`
servers). `replace: true` tells the server to tear down the existing WebRTC
session on this signaling connection first — used when switching transports
rather than running both.

### Server → Client

```json
{ "type": "answer",            "sdp": "<SDP string>", "session_id": "<uuid>" }
{ "type": "ws_transport_ready", "session_id": "<uuid>", "stream_url": "/ws/stream/<uuid>?token=<***"
}
{ "type": "error",             "message": "<reason>" }
```

The `stream_url` token is **single-use**: browsers cannot attach auth headers
to a WebSocket handshake, so the query parameter is the credential. The token
is consumed when the media socket opens; unclaimed sessions are reaped after
60 s. On `--ws-default` servers, SDP offers are rejected with an error rather
than negotiated.

## Signaling Flow

```mermaid
sequenceDiagram
    participant B as Browser
    participant WS as ws_handler
    participant SM as SessionManager
    participant DT as Drive Task (async)

    B->>WS: WebSocket connect to /ws/signal
    B->>WS: {"type":"offer","sdp":"..."}
    WS->>SM: create_session(offer_sdp)
    SM-->>WS: (session_id, answer_sdp)
    WS->>DT: tokio::spawn drive_session(session)
    WS-->>B: {"type":"answer","sdp":"...","session_id":"..."}

    loop ICE trickle
        B->>WS: {"type":"candidate","candidate":"..."}
        WS->>SM: get_session(session_id)
        WS->>SM: session.add_remote_candidate()
    end

    loop drive loop (DT)
        DT->>DT: session.drive()
        DT->>DT: drain_input_events() → input_tx.send()
        DT->>DT: check keyframe_flag
        DT->>DT: on DC open: replay cursor + clipboard
    end

    B->>WS: disconnect
    DT->>DT: SessionState::Closed → task exits
```

## Per-Session Drive Task

When a session is created, a Tokio task is spawned to drive it:

1. Calls `session.drive()` in a tight loop
2. **Input events**: Calls `drain_input_events()` and sends each event on `input_tx` to the input forwarding task. `ClipboardWrite` events are handled specially (forwarded to compositor clipboard state).
3. **Keyframe requests**: If the session's data channel signals a keyframe is needed (e.g., after resize), sets `keyframe_flag = true`.
4. **State replay**: When the data channel first opens, reads `last_cursor_json` and `last_clipboard_json` and pushes them to the session's data channel so the new peer immediately has the current state.
5. Exits when `drive()` returns `SessionState::Closed`.

## Resize Handling

Resize requests from the browser are validated before forwarding:

- Width and height must be positive
- Both dimensions must be even (required by H.264)
- Neither dimension may exceed 4096

On a valid resize, the new dimensions are sent to the resize coordinator task, which coordinates the compositor output resize and encoder reinitialization, then forces a keyframe.

## Browser Client

The browser client lives in `web/` at the repository root.

### Files

| File              | Purpose                                                                                     |
| ----------------- | ------------------------------------------------------------------------------------------- |
| `index.html`      | Entry point; video element, Connect/Disconnect buttons, clipboard panel, statistics display |
| `lumen-client.mjs`| `LumenClient` — WebRTC + WebSocket fallback logic (signaling, transport selection)          |
| `ui/*.mjs`        | Input, cursor, touch, resize, spaces, and transport-indicator modules                        |
| `lumen-ui.mjs`    | `LumenUI` — UI controller, wires client events to DOM                                       |
| `style.css`       | Page styling                                                                                |

### `LumenClient` API

```javascript
class LumenClient extends EventTarget {
    async connect(signalUrl?)  // Connect to the server (default: ws://<host>/ws/signal)
    disconnect()               // Close the active transport (WebRTC or WebSocket fallback)

    get stream()               // MediaStream containing video and audio tracks
    get state()                // 'idle' | 'connecting' | 'connected' | 'disconnected'
    get usingWsTransport()     // true while the WebSocket fallback carries media/input
}
// Events: 'statuschange'      { detail: string }
//         'statechange'       { detail: state }
//         'track'             { detail: MediaStreamTrack }
//         'transportchange'   { detail: 'webrtc' | 'websocket' | 'none' }
```

### Connection Sequence (JavaScript)

```mermaid
sequenceDiagram
    participant UI as LumenUI
    participant C as LumenClient
    participant WS as WebSocket
    participant PC as RTCPeerConnection

    UI->>C: connect()
    C->>PC: new RTCPeerConnection({ iceServers })
    C->>PC: addTransceiver('video', recvonly)
    C->>PC: addTransceiver('audio', recvonly)
    C->>PC: createDataChannel('input')
    C->>WS: connect to /ws/signal
    C->>PC: createOffer()
    C->>WS: {"type":"offer","sdp":"..."}
    WS-->>C: {"type":"answer","sdp":"...","session_id":"..."}
    C->>PC: setRemoteDescription(answer)
    loop ICE trickle
        PC-->>C: onicecandidate
        C->>WS: {"type":"candidate","candidate":"..."}
    end
    PC-->>C: ontrack (video + audio)
    C->>UI: 'track' event
    UI->>UI: videoElement.srcObject = stream
```

When ICE fails (`connectionState → 'failed'`), the client instead sends
`{"type":"ws_transport","replace":true}` over the same signaling socket and,
after receiving `ws_transport_ready`, opens `/ws/stream/{id}?token=***`
for media and input. On `--ws-default` servers the offer is never sent —
`/api/config` reports `transports: ["websocket"]` and the client skips
`RTCPeerConnection` entirely.

### Input Encoding (JavaScript)

Keyboard, mouse, and scroll events are captured from the video element and sent as JSON over the data channel:

| Browser Event           | Data Channel Message                                       |
| ----------------------- | ---------------------------------------------------------- |
| `keydown` / `keyup`     | `{ type: "keyboard_key", scancode: <evdev>, state: 1/0 }`  |
| `mousemove`             | `{ type: "pointer_motion", x: <f64>, y: <f64> }`           |
| `mousedown` / `mouseup` | `{ type: "pointer_button", btn: <linux_btn>, state: 1/0 }` |
| `wheel`                 | `{ type: "pointer_axis", x: <delta>, y: <delta> }`         |

Mouse buttons are mapped to Linux `BTN_*` codes (BTN_LEFT=272, BTN_RIGHT=273, BTN_MIDDLE=274). Keyboard keys are mapped via a static `KEY_MAP` table from DOM key names to Linux evdev scancodes.

### Clipboard Panel

The sidebar contains a shared clipboard textarea that acts as a two-way bridge between the browser and the compositor:

- **Compositor → browser**: When the compositor emits a `clipboard_update` message (e.g., the user copies text inside a remote application), the text is written into the textarea. The user can then copy it locally.
- **Browser → compositor**: Any change to the textarea (typing or pasting) is debounced 300 ms and sent as a `clipboard_write` data channel message. The compositor sets its Wayland selection to the received text, making it immediately available for pasting in remote applications.

A deduplication check in the compositor prevents the clipboard from echoing back to the browser after a `clipboard_write`, avoiding feedback loops. The textarea is also pre-populated on new connections via the `last_clipboard_json` state-replay mechanism.

## Technology Stack

| Library             | Purpose                                                                                                                     |
| ------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| `axum` 0.8          | Async HTTP/WebSocket framework                                                                                              |
| `axum-server` 0.8   | TLS-capable Axum server; used when `--tls-cert` and `--tls-key` are configured                                              |
| `tower-http` 0.6    | Middleware: CORS, request tracing                                                                                           |
| `rust-embed` 8      | Embeds browser client assets (HTML/JS/CSS) into the binary at compile time; dev builds fall back to reading files from disk |
| `pam` 0.8           | PAM authentication for Basic mode                                                                                           |
| `openidconnect` 4.x | OIDC discovery, PKCE, token exchange, and ID token validation for OAuth2 mode                                               |
| `cookie` 0.18       | Session cookie encoding/decoding for OAuth2 mode                                                                            |
| `uuid` 1.x          | Session token generation for OAuth2 mode                                                                                    |
| `tokio`             | Async runtime                                                                                                               |

## ICE policy

`/api/config` includes `iceTransportPolicy`, either `all` for normal access or `relay` for SSH mode. The browser passes this policy and the supplied ICE servers to `RTCPeerConnection`. An empty server list is honored; failed or invalid configuration stops connection setup instead of falling back to public STUN. TURN credentials remain behind the existing API authentication.

## Transport selection

`/api/config` also returns a `transports` array: `["webrtc", "websocket"]` by
default, or `["websocket"]` when the server runs with `--ws-default`. The client
checks this before creating an `RTCPeerConnection`: in websocket-only mode it
negotiates a WS session immediately. Otherwise it attempts WebRTC and falls back
to the WebSocket transport if ICE fails — see [lumen-webrtc](./lumen-webrtc.md)
for the fallback session semantics.
