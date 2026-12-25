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

The `web` CI job runs the Node test suite under `NODE_V8_COVERAGE` and converts
the raw V8 dumps to lcov with `scripts/v8-to-lcov.mjs` (no dependencies), then
uploads to Codecov under the `js` flag. To reproduce locally:

```bash
NODE_V8_COVERAGE=/tmp/v8-coverage node --test 'tests/*.test.mjs'
node scripts/v8-to-lcov.mjs /tmp/v8-coverage > coverage.info
```

The report covers shipped browser-client sources only (`web/**/*.mjs`);
tests, utility scripts, and fixtures are excluded. Line granularity is
approximate — V8 reports function ranges, not lines — so treat it as a
directional signal, not a gate.

---

## Workspace Structure

Lumen is a Cargo workspace. All business logic lives in the crates — the main binary in `src/` is thin orchestration only.

| Crate              | Path                       | Role                                               |
| ------------------ | -------------------------- | -------------------------------------------------- |
| `lumen` (binary)   | `src/`                     | Wires crates together; no business logic           |
| `lumen-compositor` | `crates/lumen-compositor/` | Wayland compositor, frame capture, input injection |
| `lumen-audio`      | `crates/lumen-audio/`      | PipeWire capture, Opus encoding                    |
| `lumen-encode`     | `crates/lumen-encode/`     | H.264 encoding (VA-API + x264 fallback)            |
| `lumen-webrtc`     | `crates/lumen-webrtc/`     | WebRTC sessions, ICE/SDP, RTP packetization        |
| `lumen-web`        | `crates/lumen-web/`        | Axum HTTP server, WebSocket signaling              |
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
