# Lumen — Architecture

This document describes the overall system architecture of Lumen: how its components are structured, how they communicate, and how data flows from the compositor to the browser.

## Crate Dependency Graph

Lumen is organized as a Cargo workspace. The main binary depends on all five specialized crates; the crates themselves are intentionally decoupled from one another.

```mermaid
graph TD
    main["lumen (binary)"]
    comp["lumen-compositor"]
    audio["lumen-audio"]
    enc["lumen-encode"]
    webrtc["lumen-webrtc"]
    web["lumen-web"]
    turn["lumen-turn"]
    gamepad["lumen-gamepad"]

    main --> comp
    main --> audio
    main --> enc
    main --> webrtc
    main --> web
    main --> turn
    main --> gamepad
```

## Component Overview

```mermaid
graph LR
    subgraph Server
        Compositor["lumen-compositor\n(Wayland compositor)"]
        Encoder["lumen-encode\n(H.264 encoder)"]
        Audio["lumen-audio\n(PipeWire + Opus)"]
        WebRTC["lumen-webrtc\n(WebRTC sessions)"]
        Web["lumen-web\n(HTTP + WS signaling)"]
    end

    subgraph Browser
        JS["JavaScript client\n(WebRTC or WebSocket)"]
    end

    Compositor -->|"CapturedFrame\n(broadcast channel)"| Encoder
    Encoder -->|"EncodedFrame\n(broadcast channel)"| WebRTC
    Audio -->|"OpusPacket\n(mpsc channel)"| WebRTC
    Compositor -->|"CursorEvent\n(broadcast channel)"| Web
    Compositor -->|"ClipboardEvent\n(broadcast channel)"| Web
    WebRTC <-->|"SRTP (RTP/UDP)\nData Channel"| JS
    WebRTC -.->|"framed media\n(binary WS, fallback)"| JS
    JS <-->|"WebSocket\n(SDP + ICE, or ws_transport)"| Web
    Web -->|"InputEvent\n(mpsc channel)"| Compositor
    Web -->|"Resize\n(mpsc channel)"| Compositor
    Web <-->|"Session control"| WebRTC
```

The `lumen-webrtc` crate owns both transports: `SessionHandle` abstracts a
WebRTC session or a WebSocket fallback session, so fan-out and input tasks
never care which wire a session uses (see [Media Transports](#media-transports)).

## Threading and Execution Model

Different parts of the system require different concurrency models. The compositor and encoders are blocking and live on dedicated threads; networking and coordination are async.

```mermaid
graph TD
    subgraph OS Threads
        CT["Compositor\ncalloop event loop\n(blocking)"]
        PW["PipeWire virtual sink\nlumen-pipewire thread\n(blocking)"]
    end

    subgraph Tokio Blocking Tasks
        AT["Audio Capture\nOpus encode loop\n(spawn_blocking)"]
        ET["Encoder\nH.264 encode loop\n(spawn_blocking)"]
    end

    subgraph Tokio Async Tasks
        IF["Input Forwarding"]
        RC["Resize Coordinator"]
        VF["Video Fan-Out"]
        AF["Audio Fan-Out"]
        CF["Cursor Fan-Out"]
        ClF["Clipboard Fan-Out"]
        WS["Web Server\n(Axum)"]
        DS["Per-Session Drive Tasks"]
    end

    PW -->|"mpsc (PcmFrame)"| AT
    CT <-->|"calloop channel"| IF
    AT -->|"mpsc"| AF
    ET -->|"broadcast"| VF
    VF --> DS
    AF --> DS
    CF --> DS
    ClF --> DS
    WS --> DS
    IF --> CT
    RC --> CT
    RC --> ET
```

## Full Data Flow

### Video Path (Compositor → Browser)

```mermaid
sequenceDiagram
    participant C as Compositor
    participant E as Encoder
    participant VF as Video Fan-Out
    participant W as WebRtcSession
    participant B as Browser

    C->>C: Render frame (GPU or CPU)
    C->>E: CapturedFrame (DMA-BUF or RGBA)
    E->>E: Encode H.264 (VA-API or x264)
    E->>VF: EncodedFrame (Annex-B NAL units)
    VF->>W: push_video(frame)
    W->>W: Packetize into RTP (90 kHz clock)
    W->>B: RTP over SRTP/UDP
    B->>B: Decode + render in <video>
```

### Input Path (Browser → Compositor)

```mermaid
sequenceDiagram
    participant B as Browser
    participant W as WebRtcSession
    participant IF as Input Forwarding Task
    participant C as Compositor

    B->>W: Data channel message (JSON InputEvent)
    W->>W: drain_input_events()
    W->>IF: InputEvent (keyboard/pointer/clipboard)
    IF->>C: InputSender::send(event)
    C->>C: inject_input() → Smithay seat dispatch
    C->>C: Focused Wayland surface receives event
```

### WebRTC Signaling (Browser ↔ Server)

```mermaid
sequenceDiagram
    participant B as Browser
    participant WS as WebSocket (lumen-web)
    participant SM as SessionManager
    participant S as WebRtcSession

    B->>WS: Connect to /ws/signal
    B->>WS: {"type":"offer","sdp":"..."}
    WS->>SM: create_session(offer_sdp)
    SM->>S: new WebRtcSession
    S-->>SM: answer SDP
    SM-->>WS: (session_id, answer_sdp)
    WS-->>B: {"type":"answer","sdp":"...","session_id":"..."}
    loop ICE trickle
        B->>WS: {"type":"candidate","candidate":"..."}
        WS->>S: add_remote_candidate()
    end
    B-->S: DTLS handshake + SRTP setup (via UDP)
    Note over B,S: Media flows directly over SRTP/UDP
```

### Cursor Synchronization

```mermaid
sequenceDiagram
    participant C as Compositor
    participant CF as Cursor Fan-Out Task
    participant W as WebRtcSession
    participant B as Browser

    C->>CF: CursorEvent (Image / Default / Hidden)
    CF->>CF: Serialize to JSON, cache as last_cursor_json
    CF->>W: push_dc_message(cursor_json)
    W->>B: Data channel message

    Note over W,B: On new connection
    W->>W: DC opens
    W->>CF: Request last_cursor_json replay
    CF->>W: push_dc_message(last_cursor_json)
    W->>B: Current cursor state immediately
```

## Communication Channels Summary

| Channel             | Type               | Producer               | Consumer(s)           | Payload              |
| ------------------- | ------------------ | ---------------------- | --------------------- | -------------------- |
| Captured frames     | `tokio::broadcast` | Compositor             | Encoder               | `CapturedFrame`      |
| Encoded frames      | `tokio::broadcast` | Encoder                | Video fan-out         | `EncodedFrame`       |
| Audio packets       | `tokio::mpsc`      | Audio capture          | Audio fan-out         | `OpusPacket`         |
| Cursor events       | `tokio::broadcast` | Compositor             | Cursor fan-out        | `CursorEvent`        |
| Clipboard events    | `tokio::broadcast` | Compositor             | Clipboard fan-out     | `ClipboardEvent`     |
| Input events        | `tokio::mpsc`      | Web/WebRTC drive tasks | Input forwarding task | `InputEvent`         |
| Resize              | `tokio::mpsc`      | Web server             | Resize coordinator    | `(u32, u32)`         |
| Compositor commands | `calloop::channel` | Async tasks            | Compositor thread     | `InputEvent`, resize |

## Media Transports

Lumen supports two transports for carrying media and input. Both are owned by
`lumen-webrtc` and exposed through the same `SessionHandle` interface, so the
rest of the pipeline (encoder fan-out, audio fan-out, input forwarding) is
transport-agnostic.

| | **WebRTC** (default) | **WebSocket fallback** |
| --- | --- | --- |
| Media | SRTP/UDP (RTP packetized H.264 + Opus) | Binary WebSocket messages (framed Annex-B H.264 + Opus) |
| Input / control | WebRTC data channel (JSON) | Text frames on the same media socket (JSON) |
| Setup | SDP offer/answer + ICE over `/ws/signal` | `ws_transport` message over `/ws/signal`, then `/ws/stream/{id}` |
| NAT traversal | ICE + embedded TURN relay | None needed — plain TCP through proxies/LBs |
| Backpressure | NACK/retransmit via str0m | Bounded queue (64 msgs); non-keyframe pushes rejected until a keyframe evicts old entries |

**When the fallback is used.** The browser tries WebRTC first. If ICE fails
(`RTCPeerConnection` reaches `connectionState: 'failed'`), the client sends
`{"type":"ws_transport"}` on the signaling socket and the server registers a
pending WebSocket session, replying with `WsTransportReady { session_id,
stream_url }`. The client opens `/ws/stream/{id}?token=<uuid>` — a single-use
token because browsers cannot attach auth headers to a WS handshake. Pending
sessions that are never claimed are reaped after 60 s (`WS_PENDING_SESSION_TTL`).

**WebSocket-only mode.** With `--ws-default` / `LUMEN_WS_DEFAULT=true` the
server advertises `websocket`-only in `/api/config`, rejects SDP offers, and
skips TURN setup entirely; the client goes straight to the fallback. This is
the default in the container images (kubernetes/LB deployments cannot carry
ICE/UDP); override with `LUMEN_WS_DEFAULT=false` to re-enable WebRTC.

**Peer semantics.** A WebSocket session registers as `WsPending` and does not
increment `peer_count` until its media socket opens (`claim_ws_session`), so
the encoder never encodes for a client that never connects. After claiming, it
behaves like any other peer: keyframes forced on connect and resize, cursor +
clipboard state replayed at stream open.

## Key Protocols

| Protocol                  | Layer             | Purpose                                           |
| ------------------------- | ----------------- | ------------------------------------------------- |
| **Wayland**               | IPC (Unix socket) | Window manager ↔ application communication        |
| **WebSocket**             | TCP/HTTP upgrade  | SDP offer/answer and ICE candidate exchange; media transport in fallback mode |
| **ICE**                   | UDP               | NAT traversal and peer connectivity establishment |
| **DTLS**                  | UDP               | Key exchange for SRTP                             |
| **SRTP**                  | UDP               | Encrypted RTP media transport                     |
| **RTP** (H.264, RFC 6184) | SRTP              | Video frame packetization and delivery            |
| **RTP** (Opus, RFC 7587)  | SRTP              | Audio packet delivery                             |
| **WebRTC Data Channel**   | SCTP over DTLS    | Input events, cursor updates, clipboard sync      |

## Rendering Paths

Lumen supports two rendering paths depending on whether a DRI render node is configured:

```mermaid
flowchart TD
    Config{"DRI node\nconfigured?"}
    Config -->|Yes| GPU["GPU Path\nGBM + EGL + GlesRenderer\nOutput: DMA-BUF (ARGB8888)"]
    Config -->|No| CPU["CPU Path\nPixmanRenderer\nOutput: RGBA buffer (Vec<u8>)"]

    GPU -->|"DMA-BUF (zero-copy)"| VAAPI["VA-API Encoder\nFFmpeg filter graph\nARGB → NV12 → H.264"]
    CPU -->|"RGBA buffer"| x264["x264 Encoder\nRGBA → I420 → H.264\n(ultrafast/zerolatency)"]

    VAAPI --> Out["EncodedFrame\n(Annex-B H.264)"]
    x264 --> Out
```

The GPU path avoids any CPU memory copy: the compositor renders into a GPU-allocated DMA-BUF, the FFmpeg filter graph maps that buffer directly into the VA-API encoder pipeline, and H.264 NAL units come out the other side.

## SSH transport

In SSH mode, the browser reaches HTTP/WebSocket signaling and the embedded TURN TCP listener through two local SSH forwards. TURN relays media and data-channel datagrams to Lumen using UDP inside the remote network namespace. Rendering and encoding follow the same GPU or software paths. See [SSH forwarding](./ssh-forwarding.md).
