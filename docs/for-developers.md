---
title: For Developers
layout: default
nav_order: 4
description: "Set up a build environment to develop and contribute to Lumen."
---

# For Developers

{: .no_toc }

<details open markdown="block">
  <summary>On this page</summary>
  {: .text-delta }
- TOC
{:toc}
</details>

This page covers everything you need to build Lumen from source, run it locally, and get oriented enough to start contributing.

> Before opening a pull request, read [`CONTRIBUTING.md`](../CONTRIBUTING.md) —
> it lists the CI-enforced rules (lint policy, panic hygiene, architecture
> constraints) and the PR checklist.

---

## Build Prerequisites

### Nix (recommended)

The repository is a flake with a ready-made dev shell that provides every native dependency (Rust toolchain, FFmpeg, PipeWire, Wayland, libpam, VA-API, etc.) plus the `LIBCLANG_PATH`/`BINDGEN_EXTRA_CLANG_ARGS` that bindgen-based crates need:

```bash
nix develop
cargo build --release
```

No system package installation required. The shell also pins the Rust toolchain to the version CI uses.

### Per-distro packages

If you prefer not to use Nix, install the development headers for your distribution before running `cargo build`.

> [!NOTE]
> Crates using bindgen (FFmpeg, PAM, DRM) need `libclang` discoverable via `LIBCLANG_PATH`. On most distros installing `clang`/`llvm` is enough; on NixOS set `LIBCLANG_PATH` to the `llvmPackages.libclang.lib` store path (the flake dev shell does this automatically).

### Fedora / RHEL

```bash
sudo dnf install \
    rust cargo \
    gcc gcc-c++ \
    cmake \
    nasm \
    pkg-config \
    clang \
    clang-devel \
    llvm \
    wayland-devel \
    libxkbcommon-devel \
    xkeyboard-config \
    pixman-devel \
    mesa-libEGL-devel \
    mesa-libGLES-devel \
    mesa-libgbm-devel \
    libdrm-devel \
    libinput-devel \
    libevdev-devel \
    systemd-devel \
    pipewire-devel \
    opus-devel \
    x264-devel \
    libva-devel \
    ffmpeg-devel \
    pam-devel \
    openssl-devel
```

You'll need the [RPM Fusion enabled](https://rpmfusion.org/Configuration).
You will also need to [Switch to full ffmpeg](https://rpmfusion.org/Howto/Multimedia).

### Ubuntu / Debian

```bash
sudo apt install \
    rustup \
    build-essential \
    cmake \
    nasm \
    pkg-config \
    git \
    clang \
    libclang-dev \
    llvm \
    libwayland-dev \
    libxkbcommon-dev \
    libpixman-1-dev \
    libegl-dev \
    libgles2-mesa-dev \
    libgbm-dev \
    libdrm-dev \
    libinput-dev \
    libevdev-dev \
    libudev-dev \
    libpipewire-0.3-dev \
    libspa-0.2-dev \
    libopus-dev \
    libx264-dev \
    libva-dev \
    libavcodec-dev \
    libavformat-dev \
    libavutil-dev \
    libavfilter-dev \
    libavdevice-dev \
    libswscale-dev \
    libswresample-dev \
    libpam0g-dev \
    libssl-dev
```

Then install Rust via rustup if not already installed:

```bash
rustup default stable
```

---

## Clone and Build

```bash
git clone https://github.com/swedishborgie/lumen.git
cd lumen
cargo build --release
```

The first build downloads and compiles all Rust dependencies along with native C/C++ libraries (FFmpeg bindings, Smithay, etc.) and will take several minutes. Subsequent builds are incremental.

For a faster iteration cycle during development:

```bash
cargo build          # debug build (faster compile, slower runtime)
cargo check          # type-check only — fastest feedback loop
```

---

## Run

```bash
cargo run --release
```

Then open `http://localhost:8080` in a browser and click **Connect**.

### Launch a Wayland client on startup

Use `--launch` to start a compositor or application once Lumen is ready:

```bash
cargo run --release -- --launch labwc
cargo run --release -- --launch "sway --config /path/to/sway.conf"
```

### Logging

Lumen uses `tracing` with `RUST_LOG`-style filtering:

```bash
# General info
RUST_LOG=info cargo run --release

# Debug a specific crate
RUST_LOG=lumen_compositor=debug cargo run --release

# Multiple targets
RUST_LOG=lumen=info,lumen_compositor=debug,lumen_webrtc=trace cargo run --release
```

---

## Tests

### Fast loop: unit + wiring tests

```bash
cargo test
```

This runs everything that doesn't need a running daemon: per-crate unit tests,
the in-process channel-wiring tests (`tests/wiring.rs`), and the browser-client
Node tests (`node --test 'tests/*.test.mjs'` — requires Node.js 22+).

The end-to-end suite is `#[ignore]`d by default, so plain `cargo test` never
blocks on it. It's optional: it needs a built daemon plus extra dependencies
(docker or podman for container mode; PipeWire for the audio tests), but when
those are present it's one command to run (see below).

### Lint and format gates

CI fails on any of these, so run them before pushing:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets   # unwrap() is denied in library crates
cargo deny check                        # supply chain (optional locally)
npm ci && npm run lint                 # browser client (web/ + tests/), ESLint 9
```

### End-to-end tests (container mode)

The e2e suite (`crates/lumen-e2e`) drives a real daemon: it connects over the
signaling WebSocket, receives media, sends input/clipboard events, and asserts
on the results. It expects a running container exposing `:8080`:

```bash
# Build the labwc variant image (see docker/README.md for other variants)
podman build -f docker/Dockerfile.labwc -t lumen:e2e .

podman run -d --name lumen-e2e --network host \
  -e E2E_NO_COMPOSITOR=1 -e E2E_FIXTURE_TIMER=1 \
  lumen:e2e --no-launch-filter

# Wait for it to become reachable, then run the suite
LUMEN_CONTAINER_CMD=podman cargo test -p lumen-e2e --test e2e -- \
  --ignored --nocapture --test-threads=1
```

`--network host` matters: the harness connects to `127.0.0.1:8080` and execs
side commands (pw-play, fixture event log) into the container.

The suite includes `e2e_ws_fallback_media_stream`, which exercises the
WebSocket fallback end to end: it negotiates `ws_transport` over the signaling
socket, verifies the single-use stream token is enforced (connecting without
it must be rejected), then collects framed media and sends input over
`/ws/stream/{id}`. Note that container images default to WebSocket-only mode
(`LUMEN_WS_DEFAULT=1`); pass `-e LUMEN_WS_DEFAULT=false` when a run needs the
WebRTC path instead.

### Coverage (unit + e2e)

Unit-test-only coverage is a single alias:

```bash
cargo cov   # cargo-llvm-cov; excludes the e2e harness crates
```

The full CI coverage picture merges unit profiles with profiles collected from
the *running daemon* during e2e tests (that's where compositor/encoder/audio
code actually executes). To reproduce locally:

```bash
# 1. Build instrumented binaries, start PipeWire + fixture + lumen,
#    and wait until :8080 is reachable
scripts/start-instrumented-lumen.sh

# 2. Run the e2e suite against the instrumented daemon
LUMEN_E2E_MODE=direct cargo test -p lumen-e2e --test e2e -- \
  --ignored --nocapture --test-threads=1

# 3. Stop lumen + fixture gracefully (SIGINT flushes the .profraw)
pkill -INT -f 'lumen --auth'; pkill -f 'lumen-e2e-fixture'
```

Profiles land under `target/llvm-cov-target/`. CI's `coverage-e2e` job does the
merge/report step (`llvm-profdata merge` + `llvm-cov report` over both the
instrumented binaries and the test harnesses); the same recipe is in
docs for reference if you want a local combined report.

### Browser-client coverage (JS)

The `web` CI job runs the Node test suite under [c8](https://github.com/bcoe/c8)
(V8 coverage → lcov) and uploads to Codecov under the `js` flag. To reproduce
locally:

```bash
npm run coverage:web   # writes coverage/lcov.info + coverage/lcov-report/
```

The report covers shipped browser-client sources only (`web/**/*.mjs`);
tests, utility scripts, and fixtures are excluded via c8's `--include`.
Line granularity comes from V8 function ranges, so treat it as a directional
signal rather than a gate.

### Performance profiling

Lumen ships an opt-in profiling path for measuring capture → encode → push
latency and frame pacing. It is additive and inert unless enabled.

**Enabling.** Set `LUMEN_PROFILE=1` in the environment of the running daemon
(e.g. via your service manager's env config). With it unset, the frame-trace ring
and browser-stats collector allocate nothing and write nothing. Trace output goes
to `$LUMEN_PROFILE_DIR` (default `/tmp/lumen-profile/`) as JSONL: one
`frames-<pid>.jsonl` per daemon process (cumulative — restart the service for a
fresh file) and one `browser-<pid>.jsonl` per connected client.

**Tools** (all under `scripts/`):

- `profile-headless.mjs` — a headless-Chrome CDP rig that establishes a real
  authenticated WebRTC session against a running server and streams for a fixed
  duration. It reads the API bearer token from `--token-file` (never argv, so the
  secret stays out of shell history):

  ```bash
  node scripts/profile-headless.mjs \
      --url https://localhost:8443 \
      --token-file /path/to/token.txt \
      --duration 20000 --port 9222 --ignore-tls [--fps N] [--no-profile]
  ```

  `--width/--height` pin a stable emulated viewport (default 1280×720) so the
  client sends one deterministic resize instead of churning over headless
  Chrome's tiny default window. `LUMEN_RIG_DEBUG=1` adds ICE/connection-state and
  WebSocket close-code probes for diagnosing session teardowns.

- `ws-fallback-probe.mjs` — drives headless Chromium against a running server
  with WebRTC disabled (or ICE failure patched in) to verify the WebSocket
  fallback end to end: `ws_transport` negotiation, decodable frames on
  `/ws/stream/{id}`, and canvas rendering.

  ```bash
  node scripts/ws-fallback-probe.mjs --url http://localhost:8080 [--port 9334]
  # Against a ws-default server (transports = ["websocket"]):
  node scripts/ws-fallback-probe.mjs --url http://localhost:8080 --ws-only
  ```

- `run-baseline.py` — repeatable measurement entry point. Snapshots trace line
  counts before/after (it never deletes — the daemon's drainer holds open append
  handles), runs the rig, reports the NEW lines, then invokes the analyzer:

  ```bash
  python3 scripts/run-baseline.py --duration 20000 --port 9222 \
      [--fps N] [--repeats N] [--label NAME]
  ```

- `analyze-profile.py` — linear-interpolated percentiles per pipeline hop
  (`capture_send_us`, `encode_start_us`, `encode_us` all/keyframe/inter,
  `push_done_us`), frame sizes, capture pacing, and browser decode stats:

  ```bash
  python3 scripts/analyze-profile.py --dir /tmp/lumen-profile
  # or pin an exact window of a cumulative file:
  python3 scripts/analyze-profile.py --frames frames-<pid>.jsonl \
      --browser browser-<pid>.jsonl --since <epoch_ms> --until <epoch_ms>
  ```

  Pacing is computed within contiguous segments (gaps > 200 ms are treated as
  session boundaries and excluded), so multi-window captures report true
  steady-state cadence rather than being skewed by inter-run pauses.

**Deterministic motion.** For reproducible load, `lumen-e2e-fixture --timer`
renders a sweeping marker at a fixed tick rate. It connects to a PID-named
Wayland socket (`wayland-lumen-<pid>`), so relaunch it after every daemon restart
— otherwise it points at a dead socket and captures nothing.

**Gotchas learned the hard way:**

- The web client **auto-connects on page load**. A rig that clicks the connect
  toggle unconditionally will, by the time it clicks, hit the *disconnect* branch
  and tear down its own healthy session ~2 s in. Always check the toggle's state
  before clicking (the rig reads the button text and only clicks when idle).
- Trace files are **cumulative per daemon PID**. Slice with `--since/--until` or
  restart the service for a clean file; never delete them while the daemon runs.
- Changing fps/codec mid-session reinitializes the encoder. The encoder loop now
  drains frames queued during that reinit so a settings change doesn't leave a
  persistent capture-to-encode backlog (see `src/tasks.rs`).

---

## Workspace Structure

Lumen is a Cargo workspace. All business logic lives in the crates — the main binary in `src/` is thin orchestration only.

| Crate              | Path                       | Role                                               |
| ------------------ | -------------------------- | -------------------------------------------------- |
| `lumen` (binary)   | `src/`                     | Wires crates together; no business logic           |
| `lumen-compositor` | `crates/lumen-compositor/` | Wayland compositor, frame capture, input injection |
| `lumen-audio`      | `crates/lumen-audio/`      | PipeWire capture, Opus encoding                    |
| `lumen-encode`     | `crates/lumen-encode/`     | H.264 encoding (VA-API + x264 fallback)            |
| `lumen-webrtc`     | `crates/lumen-webrtc/`     | WebRTC sessions (ICE/SDP/RTP) + WebSocket fallback sessions |
| `lumen-web`        | `crates/lumen-web/`        | Axum HTTP server, signaling + WS media endpoint    |
| `lumen-turn`       | `crates/lumen-turn/`       | Embedded TURN/STUN relay server                    |
| `lumen-gamepad`    | `crates/lumen-gamepad/`    | Virtual uinput gamepad devices                     |
| _(browser client)_ | `web/`                     | Vanilla JavaScript; served by `lumen-web`          |

**The crates are intentionally decoupled** — no crate depends on another crate in this workspace. Only `main.rs` wires them together by threading channels and `Arc` values through each crate's `Config` struct.

---

## Key Concepts for Contributors

### Concurrency Model

| Component       | Execution model                                   | Reason                                          |
| --------------- | ------------------------------------------------- | ----------------------------------------------- |
| Compositor      | Dedicated `std::thread` (blocking `calloop` loop) | Must never be blocked by async scheduling       |
| Encoder / Audio | `tokio::task::spawn_blocking`                     | CPU-bound; must not block the async thread pool |
| Everything else | `tokio::spawn` (async)                            | Network I/O, signaling, fan-out                 |

**Never `await` inside the compositor thread.** Use `calloop::channel` to send events to it from async tasks — not `tokio::sync` channels.

### Channel Wiring

All channels are created in `main.rs` and threaded through each crate's `Config` struct. There is no global state. When adding a new channel:

1. Define it in `main.rs`.
2. Add it to the relevant `Config` struct(s).
3. If it's a `tokio::broadcast` receiver, call `receiver()` **before** the compositor thread starts to avoid missing early frames.

### Rendering Paths

There are two paths — changes to frame-handling code must work for both:

- **GPU path** (`render_node = Some(path)`): `GlesRenderer` → DMA-BUF → VA-API encoder (zero-copy)
- **CPU path** (`render_node = None`): `PixmanRenderer` → RGBA `Vec<u8>` → x264 encoder

See the [Architecture page](../architecture#rendering-paths) for a full description.

### Error Handling

- **Library crates**: `thiserror` for typed errors returned as `Result<T, CrateError>`.
- **Main binary**: `anyhow` for context-enriched results.
- No `unwrap()` in library code — propagate with `?` and add context where helpful.

### Browser Client

The browser client (`web/`) is vanilla JavaScript with no build step. Files are served directly by `lumen-web`. Key files:

| File                   | Role                                   |
| ---------------------- | -------------------------------------- |
| `web/lumen-client.mjs` | All WebRTC logic (`LumenClient` class) |
| `web/lumen-ui.mjs`     | DOM interaction (`LumenUI` class)      |
| `web/index.html`       | Entry point                            |

Data channel messages between the browser and server are JSON. Input events from the browser use Linux evdev scancodes for keyboard (the compositor adds +8 to convert to XKB keycodes) and `BTN_*` values for mouse buttons.

---

## Configuration Reference

All options can be set via CLI flags or environment variables. Run `lumen --help` for the full list, or see the table below for the most common options.

| Flag                   | Env                        | Default         | Description                                                  |
| ---------------------- | -------------------------- | --------------- | ------------------------------------------------------------ |
| `--bind-addr`          | `LUMEN_BIND`               | `0.0.0.0:8080`  | HTTP/WebSocket bind address                                  |
| `--width`              | `LUMEN_WIDTH`              | `1920`          | Output width in pixels                                       |
| `--height`             | `LUMEN_HEIGHT`             | `1080`          | Output height in pixels                                      |
| `--fps`                | `LUMEN_FPS`                | `30.0`          | Target frames per second                                     |
| `--video-bitrate-kbps` | `LUMEN_VIDEO_BITRATE_KBPS` | `4000`          | Video encoder target bitrate (kbps)                          |
| `--dri-node`           | `LUMEN_DRI_NODE`           | _(auto-detect)_ | DRI render node for VA-API (e.g. `/dev/dri/renderD128`)      |
| `--launch`             | `LUMEN_LAUNCH`             |                 | Shell command to launch as a Wayland client on startup       |
| `--auth`               | `LUMEN_AUTH`               | `none`          | Auth mode: `none`, `basic`, `bearer`, `oauth2`               |
| `--turn-port`          | `LUMEN_TURN_PORT`          | `3478`          | Embedded TURN server UDP port (`0` to disable)               |
| `--tls-cert`           | `LUMEN_TLS_CERT`           |                 | Path to PEM TLS certificate (enables HTTPS with `--tls-key`) |
| `--tls-key`            | `LUMEN_TLS_KEY`            |                 | Path to PEM TLS private key                                  |
