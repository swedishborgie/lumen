# Main Application

**File**: `src/main.rs`

The main binary is the orchestration layer for Lumen. It parses configuration, initializes all subsystems, wires them together with channels, spawns tasks on the appropriate executors, and runs until shutdown.

## Responsibilities

- Parse CLI arguments and environment variables via `clap`
- Initialize logging/tracing
- Construct all subsystem configs and instances
- Spawn the compositor on a dedicated OS thread
- Spawn the audio capture as a blocking Tokio task
- Spawn the encoder as a blocking Tokio task
- Spawn coordination tasks (input forwarding, resize, fan-out)
- Start the Axum web server as the Tokio main task

## CLI Configuration

All options accept both a `--flag` and a `LUMEN_*` environment variable.

| Flag                          | Env Var                           | Default                        | Description                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| ----------------------------- | --------------------------------- | ------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--log-output`                | `LUMEN_LOG_OUTPUT`                | `stderr`                       | Log output destination. Values: `stderr`, `journald`, `file:/path/to/log`                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `--syslog-identifier`         | `LUMEN_SYSLOG_IDENTIFIER`         | _(binary name)_                | Syslog identifier used when logging to journald (e.g. `lumen@alice` for the systemd unit instance)                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `--desktop`                   | `LUMEN_DESKTOP`                   | _(none)_                       | Named desktop environment preset: `labwc` or `kde`. Sets a default launch command and required environment variables. Can be combined with `--launch` to override just the command while keeping preset env vars.                                                                                                                                                                                                                                                                                                                     |
| `--bind-addr`                 | `LUMEN_BIND`                      | `0.0.0.0:8080`                 | HTTP bind address                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `--hostname`                  | `LUMEN_HOSTNAME`                  | _(OS hostname)_                | Hostname shown in the browser tab title and PWA app name                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `--width`                     | `LUMEN_WIDTH`                     | `1920`                         | Display width                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `--height`                    | `LUMEN_HEIGHT`                    | `1080`                         | Display height                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `--fps`                       | `LUMEN_FPS`                       | `30.0`                         | Target frame rate                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `--video-bitrate-kbps`        | `LUMEN_VIDEO_BITRATE_KBPS`        | `4000`                         | Video encoder target bitrate (kbps)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `--max-bitrate-kbps`          | `LUMEN_MAX_BITRATE_KBPS`          | _(2× target)_                  | Peak bitrate cap in kbps for VBR encoding                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `--audio-bitrate-bps`         | `LUMEN_AUDIO_BITRATE_BPS`         | `128000`                       | Opus audio encoder bitrate (bps)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `--dri-node`                  | `LUMEN_DRI_NODE`                  | _(auto-detect)_                | GPU render node path                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `--cuda-device`               | `LUMEN_CUDA_DEVICE`               | `0`                            | CUDA device index for NVENC hardware encoding (nvenc feature only); set to empty string to disable NVENC                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `--inner-display`             | `LUMEN_INNER_DISPLAY`             | `auto`                         | Inner Wayland display for clipboard bridging; `auto` = scan `$XDG_RUNTIME_DIR`; empty string = disabled                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `--ice-servers`               | `LUMEN_ICE_SERVERS`               | `stun:stun.l.google.com:19302` | Comma-separated ICE server URLs (used only when embedded TURN is disabled)                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `--turn-port`                 | `LUMEN_TURN_PORT`                 | `3478`                         | UDP port for the embedded TURN server; set to `0` to disable                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `--turn-external-ip`          | `LUMEN_TURN_EXTERNAL_IP`          | _(auto-detect)_                | Public IP advertised as the TURN relay address; falls back to `127.0.0.1`                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `--turn-username`             | `LUMEN_TURN_USERNAME`             | _(auto-generated)_             | TURN credential username                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `--turn-password`             | `LUMEN_TURN_PASSWORD`             | _(auto-generated)_             | TURN credential password                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `--turn-min-port`             | `LUMEN_TURN_MIN_PORT`             | `50000`                        | Lowest UDP port in the TURN relay range                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `--turn-max-port`             | `LUMEN_TURN_MAX_PORT`             | `50010`                        | Highest UDP port in the TURN relay range                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `--auth`                      | `LUMEN_AUTH`                      | `basic`                        | Authentication mode: `none`, `basic` (PAM), `bearer` (preshared token), or `oauth2` (OIDC)                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `--auth-bearer-token`         | `LUMEN_AUTH_BEARER_TOKEN`         | _(required for bearer)_        | Preshared token for bearer authentication                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `--auth-oauth2-issuer-url`    | `LUMEN_AUTH_OAUTH2_ISSUER_URL`    | _(required for oauth2)_        | OIDC issuer URL                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `--auth-oauth2-client-id`     | `LUMEN_AUTH_OAUTH2_CLIENT_ID`     | _(required for oauth2)_        | OAuth2 client ID                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `--auth-oauth2-client-secret` | `LUMEN_AUTH_OAUTH2_CLIENT_SECRET` | _(required for oauth2)_        | OAuth2 client secret                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `--auth-oauth2-redirect-uri`  | `LUMEN_AUTH_OAUTH2_REDIRECT_URI`  | _(required for oauth2)_        | Full callback URL, e.g. `http://localhost:8080/auth/callback`                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `--auth-oauth2-subject`       | `LUMEN_AUTH_OAUTH2_SUBJECT`       | _(required for oauth2)_        | Expected `sub` claim in the ID token                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `--launch`                    | `LUMEN_LAUNCH`                    | _(none)_                       | Shell command to launch as a Wayland client once the compositor socket is ready (passed to `/bin/sh -c`). When `--desktop` is also set, this overrides only the launch command; the preset's required environment variables are still applied. Available presets: `labwc` (lightweight wlroots-based compositor; default command: `labwc`) and `kde` (KDE Plasma via `dbus-run-session startplasma-wayland`; sets `QT_QPA_PLATFORM=wayland`, `XDG_CURRENT_DESKTOP=KDE`, `XDG_SESSION_TYPE=wayland`, and other required KDE env vars). |
| `--output`                    | _(none)_                          | _(none)_                       | Experimental: mirror an existing Wayland desktop instead of launching one. Attaches to the named output (monitor) via wlr-screencopy capture + virtual keyboard/pointer input injection; conflicts with --desktop/--launch. Workspace switching (Spaces sidebar) additionally requires Hyprland >= 0.55 and is auto-enabled when HYPRLAND_INSTANCE_SIGNATURE is present in the session. |
| `--browser-origin`            | `LUMEN_BROWSER_ORIGIN`            | _(none)_                       | Browser origin allowed to control the live desktop (scheme + host + port), e.g. https://desktop.example.net. Required with --output unless using the default SSH loopback origin. |
| `--tls-cert`                  | `LUMEN_TLS_CERT`                  | _(none)_                       | Path to a PEM-encoded TLS certificate chain (enables HTTPS when combined with `--tls-key`)                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `--tls-key`                   | `LUMEN_TLS_KEY`                   | _(none)_                       | Path to a PEM-encoded TLS private key (must be provided together with `--tls-cert`)                                                                                                                                                                                                                                                                                                                                                                                                                                                   |

## Task Spawn Model

```mermaid
graph TD
    main["main()"]
    comp["std::thread::spawn\nCompositor\n(calloop, blocking)"]
    audio["spawn_blocking\nAudio Capture\n(PipeWire loop)"]
    encoder["spawn_blocking\nEncoder Loop\n(H.264 encode)"]
    launch["spawn_blocking\n--launch child\n(optional)"]
    gamepad["spawn_blocking\nGamepad Manager\n(uinput loop)"]
    input_fwd["tokio::spawn\nInput Forwarding Task"]
    resize["tokio::spawn\nResize Coordinator Task"]
    video_fan["tokio::spawn\nVideo Fan-Out Task"]
    audio_fan["tokio::spawn\nAudio Fan-Out Task"]
    cursor_fan["tokio::spawn\nCursor Fan-Out Task"]
    clip_fan["tokio::spawn\nClipboard Fan-Out Task"]
    web["tokio main task\nWeb Server (Axum)"]

    main --> comp
    main --> audio
    main --> encoder
    main --> launch
    main --> gamepad
    main --> input_fwd
    main --> resize
    main --> video_fan
    main --> audio_fan
    main --> cursor_fan
    main --> clip_fan
    main --> web
```

## Channel Wiring

The following channels connect the tasks. All channels are created in `main()` before any task is spawned, so every task receives its channel ends at construction time.

```mermaid
flowchart LR
    Comp["Compositor\n(OS thread)"]
    Enc["Encoder\n(blocking task)"]
    Aud["Audio Capture\n(blocking task)"]
    IF["Input Forwarding\n(async task)"]
    RC["Resize Coordinator\n(async task)"]
    VF["Video Fan-Out\n(async task)"]
    AF["Audio Fan-Out\n(async task)"]
    CF["Cursor Fan-Out\n(async task)"]
    ClF["Clipboard Fan-Out\n(async task)"]
    WS["Web Server\n(Axum / async)"]
    Session["SessionHandle\n(WebRTC or WS, per peer)"]

    Comp -->|"broadcast CapturedFrame"| Enc
    Comp -->|"broadcast CursorEvent"| CF
    Comp -->|"broadcast ClipboardEvent"| ClF
    Enc -->|"broadcast EncodedFrame"| VF
    Aud -->|"mpsc OpusPacket"| AF
    IF -->|"calloop channel InputEvent"| Comp
    RC -->|"calloop channel Resize"| Comp
    RC -->|"signal"| Enc
    VF -->|"push_video"| Session
    AF -->|"push_audio"| Session
    CF -->|"broadcast_control_message"| Session
    ClF -->|"broadcast_control_message"| Session
    WS -->|"mpsc InputEvent"| IF
    WS -->|"mpsc (u32,u32)"| RC
    Session -->|"drain_input_events"| IF
```

## Task Descriptions

### Compositor (OS thread)

```rust
std::thread::spawn(|| compositor.run())
```

Runs the Smithay calloop event loop. Emits frames, cursor events, and clipboard events on broadcast channels. Receives `InputEvent`s and resize commands via calloop channels.

### Audio Capture (blocking task)

```rust
tokio::task::spawn_blocking(|| audio_capture.run())
```

Runs the PipeWire capture loop. Sends `OpusPacket`s on an mpsc channel to the audio fan-out task.

### Encoder (blocking task)

```rust
tokio::task::spawn_blocking(|| encoder_loop(...))
```

Receives `CapturedFrame`s from the compositor broadcast channel. Encodes each frame (skipping when peer count is zero). Checks `keyframe_flag` before each encode. Sends `EncodedFrame`s on a broadcast channel to the video fan-out task.

### Input Forwarding Task

```rust
tokio::spawn(async { input_forwarding_loop(...) })
```

Receives `InputEvent`s from the web server's mpsc channel. Forwards them to the compositor via `InputSender`. `ClipboardWrite` events are handled separately to update the compositor's clipboard state.

### Resize Coordinator Task

```rust
tokio::spawn(async { resize_loop(...) })
```

Receives resize requests `(width, height)` from the web server. Sends the resize command to the compositor via `InputSender::resize()`. Signals the encoder to reinitialize for the new dimensions. Forces a keyframe immediately after resize.

### Video Fan-Out Task

```rust
tokio::spawn(async { video_fan_out_loop(...) })
```

Receives `EncodedFrame`s from the encoder broadcast channel. On each frame, locks the session list from `SessionManager::all_sessions()` and calls `session.push_video(frame)` for every active peer. Sessions are `SessionHandle`s — WebRTC or WebSocket fallback — so this task is transport-agnostic; a `false` return (WS backpressure drop) sets the shared keyframe flag.

### Audio Fan-Out Task

```rust
tokio::spawn(async { audio_fan_out_loop(...) })
```

Receives `OpusPacket`s from the audio capture mpsc channel. Distributes to all active sessions (WebRTC or WebSocket) via `session.push_audio(packet)`.

### Cursor Fan-Out Task

```rust
tokio::spawn(async { cursor_fan_out_loop(...) })
```

Receives `CursorEvent`s from the compositor broadcast channel. Serializes each event to JSON. Updates `last_cursor_json` (shared state for new-connection replay). Broadcasts the JSON to all sessions via `SessionManager::broadcast_control_message()` (WebRTC data channel or WS text frames, depending on transport).

### Clipboard Fan-Out Task

```rust
tokio::spawn(async { clipboard_fan_out_loop(...) })
```

Same pattern as cursor fan-out, but for `ClipboardEvent`s. Updates `last_clipboard_json` and broadcasts to all peers.

### Web Server (main async task)

```rust
web_server.run().await
```

The Axum server runs on the Tokio main task. It serves static files and handles WebSocket connections. For each new WebSocket connection, it spawns a per-session drive task (see [lumen-web](./lumen-web.md)).

## Complete Data Flow Walkthrough

The following traces a single rendered frame all the way to the browser and a click event back:

The walkthrough below shows the WebRTC path; with a WebSocket fallback session
the fan-out is identical (`push_video`/`drain_input_events` on `SessionHandle`),
only the wire differs — framed binary messages instead of SRTP/RTP, and text
frames instead of data-channel JSON.

```mermaid
sequenceDiagram
    participant App as Application (window)
    participant C as Compositor
    participant E as Encoder
    participant VF as Video Fan-Out
    participant W as SessionHandle
    participant B as Browser

    App->>C: Wayland surface commit
    C->>C: render_and_capture() → GPU or CPU frame
    C->>E: broadcast CapturedFrame
    E->>E: H.264 encode (VA-API or x264)
    E->>VF: broadcast EncodedFrame
    VF->>W: push_video(frame)
    W->>W: RTP packetize (90 kHz clock)
    W->>B: SRTP/UDP

    B->>B: Decode + render in <video>
    B->>W: Data channel: {"type":"pointer_button","btn":272,"state":1}
    W->>W: drain_input_events()
    W->>VF: (drive task) InputEvent
    VF->>C: InputSender::send(PointerButton)
    C->>C: inject_input() → Smithay seat
    C->>App: wl_pointer.button event
    App->>App: Handle click (e.g., open menu)
    App->>C: Wayland surface commit (updated frame)
```

## Shared State (Arc-wrapped)

| Value               | Type                          | Shared Between                             |
| ------------------- | ----------------------------- | ------------------------------------------ |
| Session manager     | `Arc<SessionManager>`         | Web server, fan-out tasks                  |
| Peer count          | `Arc<AtomicUsize>`            | Encoder loop, session manager              |
| Keyframe flag       | `Arc<AtomicBool>`             | Encoder loop, web server/drive tasks       |
| Last cursor JSON    | `Arc<Mutex<Option<Vec<u8>>>>` | Cursor fan-out, per-session drive tasks    |
| Last clipboard JSON | `Arc<Mutex<Option<Vec<u8>>>>` | Clipboard fan-out, per-session drive tasks |

## SSH forwarding

`--ssh` enables relay-only TURN/TCP through SSH. `--ssh-turn-port` selects the client-side forwarded TURN port, `--turn-tcp` enables TCP independently, and `--turn-bind-ip` controls TURN listener and relay binding. See [SSH forwarding](../ssh-forwarding.md) for defaults, environment variables, and deployment commands.
