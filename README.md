<p align="center">
    <img src="web/images/lumen-text.svg" alt="Lumen">
<p>

[![Code Coverage](https://img.shields.io/codecov/c/github/swedishborgie/lumen)](https://app.codecov.io/github/swedishborgie/lumen)
[![Build Status](https://img.shields.io/github/actions/workflow/status/swedishborgie/lumen/ci.yml)](https://github.com/swedishborgie/lumen/actions/workflows/ci.yml)

**Lumen** is a Wayland compositor that streams your Linux desktop to a web browser over WebRTC — no client software required.

> [!WARNING]
> This project is currently experimental and not yet stable. Use at your own risk! Please report any problems you encounter.

<p align="center">
    <img src="screenshot.png" alt="Screenshot">
<p>

## Purpose & Goals

Lumen exists to replace legacy Linux remote desktop solutions (VNC, RDP, NX, and similar) for the Wayland era. The goal is to provide a high-performance, low-latency desktop streaming experience accessible from any modern browser, with no plugins or native clients needed on the viewer side.

Supports desktop and mobile browsers, including ChromeOS, Android and iOS. Connect
from wherever you are.

## Why another Remote Desktop Solution?

There are countless other solutions to this problem, so why another?

- Many applications don't work (well) with Wayland making them difficult to configure
  and use on bleeding edge Linux distributions.
- Most require client side software making it difficult or inconsistent to use
  if you use multiple types of devices or operating systems.
- Hardware acceleration support is inconsistent, they either rely entirely on
  software rendering or specific encoding hardware making them difficult to use
  or slow for realtime applications.

## Key Features

- **Wayland-Native**: Built on [Smithay](https://github.com/Smithay/smithay) — modern, secure window management and frame capture.
- **WebRTC Streaming**: Low-latency H.264 video and Opus audio delivered directly to any modern browser via the [str0m](https://github.com/algesten/str0m) WebRTC stack.
- **Hardware Acceleration**: VA-API (Intel/AMD) zero-copy H.264 encoding with automatic x264 software fallback (experimental NVENC support exists).
- **System Audio**: PipeWire capture encoded to Opus.
- **Interactive Input**: Keyboard, mouse, and clipboard forwarded from the browser back into the Wayland session.
- **Embedded TURN Server**: Built-in TURN relay so the stream works across NAT without an external relay.
- **WebSocket Fallback**: If ICE fails, or when configured as WebSocket-only (`--ws-default`), media and input move to a WebSocket transport — works through proxies, load balancers, and Kubernetes ingress where UDP cannot. Default in the container images.
- **Authentication**: Optional auth modes — HTTP Basic (PAM), bearer token, or OAuth2/OIDC.
- **TLS**: Native HTTPS/WSS support via PEM certificate and key.
- **Single Binary**: Built-in web server and signaling — just run `lumen` and open a browser.

## Project Structure

Lumen is organized as a Rust workspace with several specialized crates:

- **`lumen-compositor`**: The core Wayland compositor logic using Smithay. Handles window management, rendering, and frame capture.
- **`lumen-webrtc`**: Manages WebRTC sessions, ICE negotiation (via str0m), and RTP packetization for H.264 and Opus.
- **`lumen-encode`**: Video encoding abstraction layer. Supports VA-API and software (x264) backends.
- **`lumen-audio`**: Creates a virtual PipeWire audio sink; applications route audio to it, and the crate captures, encodes with Opus, and delivers packets for WebRTC.
- **`lumen-web`**: An Axum-based web server that serves the frontend client and handles WebSocket signaling.
- **`lumen-turn`**: Embedded TURN/STUN relay server so WebRTC peers behind NAT can exchange media without an external relay.
- **`lumen-gamepad`**: Virtual gamepad devices via `uinput` — browser-connected gamepads appear as standard `/dev/input` devices to applications.
- **`web/`**: The frontend browser client built with vanilla JavaScript and Web APIs.

## Installation

### From a package (.deb / .rpm)

Download the latest package for your distribution from the [Lumen releases page](https://github.com/swedishborgie/lumen/releases/latest), then install it:

```bash
# Ubuntu / Debian
sudo apt install ./lumen_*_amd64.deb

# Fedora / RHEL
sudo dnf install ./lumen-*.rpm
```

After installation, create a config file and start the service:

```bash
sudo cp /etc/lumen/example.env /etc/lumen/<username>.env
sudo nano /etc/lumen/<username>.env   # set LUMEN_LAUNCH, auth, etc.
sudo systemctl start lumen@<username>
```

See [`pkgs/README.md`](pkgs/README.md) for the full build, configuration, and service management guide.

### On NixOS (flake)

The repository is a flake that builds Lumen and ships a NixOS module. Add it as
an input and import the module:

```nix
inputs.lumen.url = "github:swedishborgie/lumen";
inputs.lumen.inputs.nixpkgs.follows = "nixpkgs";

modules = [
  lumen.nixosModules.lumen
  ({ ... }: {
    services.lumen.enable = true;
    services.lumen.users = [ "alice" ];
  })
];
```

This installs Lumen system-wide and provides a `lumen@<username>` systemd
template service. See
[`docs/getting-started/nixos.md`](docs/getting-started/nixos.md) for the full
option reference, secrets handling, and the development shell.

### From a container (Podman / Docker)

Pre-built images are available on the GitHub Container Registry:

```bash
# labwc (lightweight Wayland compositor) — recommended
podman run --rm -it --device /dev/dri --network host ghcr.io/swedishborgie/lumen:latest-labwc

# KDE Plasma 6
podman run --rm -it --device /dev/dri --network host ghcr.io/swedishborgie/lumen:latest-kde
```

See [`docker/README.md`](docker/README.md) for full GPU passthrough, gamepad,
and networking options. A **Hyprland** desktop image is also available (built
from source via `docker/Dockerfile.hyprland`) — it runs a Hyprland session to be
mirrored by [existing-desktop mode](#share-an-existing-desktop-session-experimental)
rather than streaming a Lumen-managed desktop.

---

## Building from Source

### Prerequisites

- Rust (latest stable)
- PipeWire
- VA-API compatible drivers (optional, for hardware acceleration)
- Build tools: `cmake` and `make` (used to build the vendored Opus library)
- Native library development headers: `libx264`, `libva`, `libpipewire`, `libwayland`, `libxkbcommon`, `libpixman`, `libinput`, `libpam`, `libssl`, and FFmpeg

See [`docs/for-developers.md`](docs/for-developers.md) for the full per-distro package list.

Want to contribute? See [`CONTRIBUTING.md`](CONTRIBUTING.md) for the rules CI enforces and how to submit a PR.

### Build

```bash
cargo build --release
```

### Run

You can run Lumen with default settings:

```bash
cargo run --release
```

Then, open your browser and navigate to `http://localhost:8080`.

### Configuration

All options can be set via command-line flags or environment variables.

#### Core

| Flag                   | Env                        | Default                        | Description                                                                                              |
| ---------------------- | -------------------------- | ------------------------------ | -------------------------------------------------------------------------------------------------------- |
| `--bind-addr`          | `LUMEN_BIND`               | `0.0.0.0:8080`                 | Address to bind the web server to                                                                        |
| `--hostname`           | `LUMEN_HOSTNAME`           | _(OS hostname)_                | Hostname shown in the browser tab title and PWA app name                                                 |
| `--width`              | `LUMEN_WIDTH`              | `1920`                         | Output width in pixels                                                                                   |
| `--height`             | `LUMEN_HEIGHT`             | `1080`                         | Output height in pixels                                                                                  |
| `--fps`                | `LUMEN_FPS`                | `30.0`                         | Target frames per second                                                                                 |
| `--video-bitrate-kbps` | `LUMEN_VIDEO_BITRATE_KBPS` | `4000`                         | Target video bitrate (kbps)                                                                              |
| `--max-bitrate-kbps`   | `LUMEN_MAX_BITRATE_KBPS`   | `2× video-bitrate`             | Peak VBR bitrate cap (kbps)                                                                              |
| `--audio-bitrate-bps`  | `LUMEN_AUDIO_BITRATE_BPS`  | `128000`                       | Opus audio bitrate (bps)                                                                                 |
| `--dri-node`           | `LUMEN_DRI_NODE`           | _(auto-detected)_              | DRI render node for VA-API (e.g. `/dev/dri/renderD128`)                                                  |
| `--cuda-device`        | `LUMEN_CUDA_DEVICE`        | `0`                            | CUDA device index for NVENC hardware encoding (nvenc feature only); set to empty string to disable NVENC |
| `--inner-display`      | `LUMEN_INNER_DISPLAY`      | `auto`                         | Wayland socket of a nested compositor to bridge clipboard from; set to `""` to disable                   |
| `--ice-servers`        | `LUMEN_ICE_SERVERS`        | `stun:stun.l.google.com:19302` | Comma-separated ICE/STUN server URLs                                                                     |
| `--ws-default`         | `LUMEN_WS_DEFAULT`         | `false`                        | WebSocket-only transport (no WebRTC/TURN). Default in container images; set to `false` or `0` there to re-enable WebRTC |
| `--launch`             | `LUMEN_LAUNCH`             |                                | Shell command to launch as a Wayland client once the compositor is ready (e.g. `labwc`, `sway`)          |

#### SSH-only access

Use `--ssh --bind-addr 127.0.0.1:8080 --ssh-turn-port 13478` to carry WebRTC through TURN/TCP. Forward HTTP and TURN with:

```sh
ssh -N -o ExitOnForwardFailure=yes \
  -L 127.0.0.1:8080:127.0.0.1:8080 \
  -L 127.0.0.1:13478:127.0.0.1:3478 user@remote-host
```

Open `http://127.0.0.1:8080`. Keep your normal authentication and desktop launch options. UDP stays inside the remote host or container. See [SSH forwarding](dev-docs/ssh-forwarding.md) for settings, container deployment, and verification.

### Share an existing desktop session (experimental)

From a terminal inside your running Wayland session, use your compositor's
monitor listing (`hyprctl monitors` on Hyprland) to find the output you want
to share. Use the same authentication and WebRTC settings as for a Lumen-
managed desktop. For example, with native HTTPS:

```sh
lumen --output DP-1 --auth basic \
  --bind-addr 0.0.0.0:8443 \
  --browser-origin https://desktop.example.net:8443 \
  --tls-cert /path/to/fullchain.pem --tls-key /path/to/key.pem
```

Open `https://desktop.example.net:8443` in the browser; no SSH tunnel is
required. Set `--browser-origin` to the URL's scheme, hostname, and port (if
non-default). If a trusted reverse proxy terminates HTTPS, keep that public
origin, bind Lumen to loopback, omit the TLS files, and proxy WebSocket upgrades
as well as HTTP. WebRTC still needs a reachable ICE path; proxying HTTPS alone
does not carry media. To use SSH forwarding instead, use the loopback setup above
with `--output DP-1`; `--browser-origin` is optional for that setup.

Capture and input work on any compositor that exposes `zwlr_screencopy`,
a virtual keyboard, and an output-bound virtual pointer. The browser's
**Spaces** sidebar (workspace switching) additionally requires Hyprland
0.55 or newer with a Lua config; it is enabled automatically when
`HYPRLAND_INSTANCE_SIGNATURE` from the running session is present.

This mode supports one authenticated viewer, SDR video with software H.264,
and a US keyboard layout. The capture width and height must both be even.
This mode does not forward audio, clipboard, or gamepads, create a monitor,
or resize the host's desktop.

#### Transport: WebRTC and WebSocket

Lumen streams over **WebRTC** by default (SRTP/UDP, with the embedded TURN
server for NAT traversal). When ICE cannot establish a UDP path — locked-down
networks, Kubernetes ingress, load balancers that only forward TCP — the browser
automatically falls back to a **WebSocket media transport**: the same H.264/Opus
stream and input events, carried over a single TCP connection on port 8080.

With `--ws-default` / `LUMEN_WS_DEFAULT=true`, WebRTC is disabled entirely and
WebSocket is the only transport: TURN setup is skipped, SDP offers are rejected,
and `/api/config` advertises `websocket`-only. This is the default in the
container images; set `LUMEN_WS_DEFAULT=false` to re-enable WebRTC there.

#### TURN Server

Lumen includes an embedded TURN server to relay WebRTC traffic across NAT. It is enabled by default on port 3478 (and skipped entirely in WebSocket-only mode).

| Flag                 | Env                      | Default            | Description                                          |
| -------------------- | ------------------------ | ------------------ | ---------------------------------------------------- |
| `--ssh` | `LUMEN_SSH` | `false` | Use relay-only TURN/TCP through SSH |
| `--ssh-turn-port` | `LUMEN_SSH_TURN_PORT` | TURN port | Local forwarded TURN port |
| `--turn-tcp` | `LUMEN_TURN_TCP` | `false` | Enable and advertise TCP TURN |
| `--turn-bind-ip` | `LUMEN_TURN_BIND_IP` | Mode-dependent | TURN listener and relay socket bind IP |
| `--turn-port`        | `LUMEN_TURN_PORT`        | `3478`             | TURN port, UDP and optionally TCP (set to `0` to disable) |
| `--turn-external-ip` | `LUMEN_TURN_EXTERNAL_IP` | _(auto-detected)_  | Public IP to advertise as the TURN relay address     |
| `--turn-username`    | `LUMEN_TURN_USERNAME`    | _(auto-generated)_ | TURN username                                        |
| `--turn-password`    | `LUMEN_TURN_PASSWORD`    | _(auto-generated)_ | TURN password                                        |
| `--turn-min-port`    | `LUMEN_TURN_MIN_PORT`    | `50000`            | Low end of UDP relay port range                      |
| `--turn-max-port`    | `LUMEN_TURN_MAX_PORT`    | `50010`            | High end of UDP relay port range                     |

#### Authentication

| Flag                          | Env                               | Default | Description                                                                             |
| ----------------------------- | --------------------------------- | ------- | --------------------------------------------------------------------------------------- |
| `--auth`                      | `LUMEN_AUTH`                      | `basic` | Auth mode: `none`, `basic` (PAM), `bearer`, or `oauth2` (OIDC)                          |
| `--auth-bearer-token`         | `LUMEN_AUTH_BEARER_TOKEN`         |         | `[bearer]` Preshared token; clients must send `Authorization: Bearer <token>`           |
| `--auth-oauth2-issuer-url`    | `LUMEN_AUTH_OAUTH2_ISSUER_URL`    |         | `[oauth2]` OIDC issuer URL (discovery fetched from `/.well-known/openid-configuration`) |
| `--auth-oauth2-client-id`     | `LUMEN_AUTH_OAUTH2_CLIENT_ID`     |         | `[oauth2]` OAuth2 client ID                                                             |
| `--auth-oauth2-client-secret` | `LUMEN_AUTH_OAUTH2_CLIENT_SECRET` |         | `[oauth2]` OAuth2 client secret                                                         |
| `--auth-oauth2-redirect-uri`  | `LUMEN_AUTH_OAUTH2_REDIRECT_URI`  |         | `[oauth2]` Full redirect URI (e.g. `http://localhost:8080/auth/callback`)               |
| `--auth-oauth2-subject`       | `LUMEN_AUTH_OAUTH2_SUBJECT`       |         | `[oauth2]` Expected `sub` claim; access denied if it doesn't match                      |

#### TLS

| Flag         | Env              | Description                                                                     |
| ------------ | ---------------- | ------------------------------------------------------------------------------- |
| `--tls-cert` | `LUMEN_TLS_CERT` | Path to a PEM TLS certificate chain; enables HTTPS when paired with `--tls-key` |
| `--tls-key`  | `LUMEN_TLS_KEY`  | Path to a PEM TLS private key; must be provided together with `--tls-cert`      |

## Architecture

1. **Compositor**: Renders the desktop/applications. Frames are captured and sent to the Encoder.
2. **Audio**: Captures audio samples from PipeWire and encodes them into Opus packets.
3. **Encoder**: Takes raw frames and produces H.264 bitstream (using VA-API if available).
4. **Signaling**: The browser connects to the Web Server via WebSocket to exchange SDP offers/answers and ICE candidates.
5. **Media transport**: H.264 and Opus packets are sent over SRTP once the peer connection is established, with input events returning via WebRTC Data Channels. If ICE fails, both move to a WebSocket fallback session on port 8080 instead.
6. **Input**: The Compositor receives input events and injects them into the virtual keyboard/pointer devices.

The architecture for this application was heavily inspired by the excellent
[Selkies](https://github.com/selkies-project/selkies) and [Pixelflux](https://github.com/linuxserver/pixelflux) projects.
