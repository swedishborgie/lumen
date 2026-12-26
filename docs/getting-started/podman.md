---
title: Docker / Podman
layout: default
parent: Getting Started
nav_order: 1
description: "Run Lumen inside a Podman container with a bundled desktop environment (labwc, KDE Plasma, or Hyprland) and Firefox."
---

# Docker / Podman

{: .no_toc }

<details open markdown="block">
  <summary>On this page</summary>
  {: .text-delta }
- TOC
{:toc}
</details>

The Lumen container images bundle a complete desktop environment — **labwc**, **KDE Plasma**, or **Hyprland** — along with **XWayland** and **Firefox**. The labwc and KDE images run on Ubuntu; the Hyprland image runs on Arch (Ubuntu only ships an older Hyprland than Lumen's workspace picker supports). It's the fastest way to try Lumen without installing anything on your host system.

{: .note }
The instructions below use `podman`. `docker` works as a drop-in replacement for every command.

---

## Pull the Image

Pre-built images are available on the GitHub Container Registry. Choose the desktop environment you want:

```bash
# labwc (lightweight Wayland compositor) — default
podman pull ghcr.io/swedishborgie/lumen:latest-labwc

# KDE Plasma 6
podman pull ghcr.io/swedishborgie/lumen:latest-kde
```

| Image tag                      | Desktop                                   | Terminal |
| ------------------------------ | ----------------------------------------- | -------- |
| `latest-labwc` _(recommended)_ | labwc — lightweight wlroots compositor    | foot     |
| `latest-kde`                   | KDE Plasma 6 (kwin_wayland + plasmashell) | Konsole  |

{: .note }
A **Hyprland** desktop image is also available for testing Lumen's
[existing-desktop mirroring mode](#hyprland-image). It is not published to the
classic registry tags (it is a mirror *target*, not a Lumen-managed desktop) —
build it from source with `docker/Dockerfile.hyprland`; see below.

---

## Run the Container

### Recommended: host networking

Podman's default NAT networking can interfere with WebRTC UDP flows even when ports are mapped. Using `--network host` bypasses NAT entirely and is the recommended approach:

```bash
podman run --rm -it --device /dev/dri --network host ghcr.io/swedishborgie/lumen:latest-labwc
```

Open `http://localhost:8080` in a browser and click **Connect**.

### No GPU (CPU / Pixman renderer)

Works on any Linux machine without a GPU:

```bash
podman run --rm -it --network host ghcr.io/swedishborgie/lumen:latest-labwc
```

### AMD or Intel GPU passthrough

Pass the DRI device group to enable VA-API hardware encoding:

```bash
podman run --rm -it \
    --device /dev/dri \
    --security-opt label=disable \
    --network host \
    ghcr.io/swedishborgie/lumen:latest-labwc
```

### NVIDIA GPU passthrough (CDI)

Requires the [NVIDIA Container Toolkit (CDI)](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/install-guide.html) on the host:

```bash
podman run --rm -it \
    --device nvidia.com/gpu=all \
    --security-opt label=disable \
    --network host \
    ghcr.io/swedishborgie/lumen:latest-labwc
```

### Gamepad / joystick passthrough

Lumen can forward browser gamepad input to virtual Linux input devices via `uinput`. Pass `/dev/uinput` and add the `input` group to enable this:

```bash
podman run --rm -it \
    --device /dev/uinput \
    --group-add input \
    --network host \
    ghcr.io/swedishborgie/lumen:latest-labwc
```

{: .note }
The `uinput` kernel module must be loaded on the host (`lsmod | grep uinput`). Load it with `sudo modprobe uinput` if not. The `input` group is granted write access to `/dev/uinput` by the udev rule installed with the package (`pkgs/70-lumen-uinput.rules`). If `/dev/uinput` is not passed, Lumen starts normally and gamepad support is simply disabled.

You can combine `--device /dev/uinput --group-add input` with GPU passthrough flags as needed.

### Port mapping (alternative to host networking)

If you prefer explicit port mapping instead of `--network host`:

```bash
podman run --rm -it \
    --device /dev/dri \
    --security-opt label=disable \
    -p 8080:8080 \
    -p 3478:3478/udp \
    -p 50000-50010:50000-50010/udp \
    ghcr.io/swedishborgie/lumen:latest-labwc
```

---

## Port Reference

| Port          | Protocol | Purpose                             |
| ------------- | -------- | ----------------------------------- |
| `8080`        | TCP      | HTTP server, WebSocket signaling + fallback media stream |
| `3478`        | UDP      | TURN server (NAT traversal control; WebRTC mode only)    |
| `50000–50010` | UDP      | TURN relay data channels (WebRTC mode only)              |

The embedded TURN server handles NAT traversal automatically. The browser receives TURN credentials via `/api/config` — no manual configuration is required.

### WebSocket transport (container default)

Container images ship with the **WebSocket transport** enabled by default
(`LUMEN_WS_DEFAULT=1`). This skips WebRTC and ICE entirely: media travels over
a single WebSocket connection, which works through Kubernetes ingress, load
balancers, and reverse proxies that cannot carry UDP. The trade-off is no NAT
traversal — fine when the container is already reachable (port-forwarded, behind
a proxy, or on a tailnet), but not for arbitrary NAT.

To re-enable WebRTC with the embedded TURN server (e.g. plain `podman run
--network host` on a LAN, where ICE/UDP works):

```bash
podman run ... -e LUMEN_WS_DEFAULT=0 ghcr.io/swedishborgie/lumen:latest-labwc
```

To **disable** the TURN server while keeping WebRTC:

```bash
podman run ... -e LUMEN_TURN_PORT=0 ghcr.io/swedishborgie/lumen:latest-labwc
```

---

## Remote Access

To allow WebRTC connections from other machines on your network, set `LUMEN_TURN_EXTERNAL_IP` to the host's reachable IP address:

```bash
podman run --rm -it \
    --device /dev/dri \
    --security-opt label=disable \
    --network host \
    -e LUMEN_TURN_EXTERNAL_IP=192.168.1.100 \
    ghcr.io/swedishborgie/lumen:latest-labwc
```

---

## Environment Variables

| Variable                   | Default            | Description                                               |
| -------------------------- | ------------------ | --------------------------------------------------------- |
| `LUMEN_BIND`               | `0.0.0.0:8080`     | HTTP server bind address                                  |
| `LUMEN_DRI_NODE`           | _(auto-detected)_  | Override the DRI render node (e.g. `/dev/dri/renderD128`) |
| `LUMEN_TURN_PORT`          | `3478`             | TURN server UDP port. Set to `0` to disable.              |
| `LUMEN_TURN_EXTERNAL_IP`   | `127.0.0.1`        | IP advertised as the TURN relay address                   |
| `LUMEN_TURN_USERNAME`      | `(auto-generated)` | TURN credential username                                  |
| `LUMEN_TURN_PASSWORD`      | `(auto-generated)` | TURN credential password                                  |
| `LUMEN_TURN_MIN_PORT`      | `50000`            | Start of TURN relay UDP port range                        |
| `LUMEN_TURN_MAX_PORT`      | `50010`            | End of TURN relay UDP port range                          |
| `LUMEN_WIDTH`              | `1920`             | Output width in pixels                                    |
| `LUMEN_HEIGHT`             | `1080`             | Output height in pixels                                   |
| `LUMEN_FPS`                | `30.0`             | Target frames per second                                  |
| `LUMEN_VIDEO_BITRATE_KBPS` | `4000`             | Video encoder target bitrate (kbps)                       |
| `LUMEN_WS_DEFAULT`         | `1` *(containers)* | `1`: WebSocket-only transport (no WebRTC/TURN). `0`: re-enable WebRTC + TURN |

---

## SELinux / AppArmor Note

On hosts with SELinux or AppArmor enforcement, GPU device passthrough may require additional flags:

```bash
--security-opt label=disable        # SELinux
--security-opt apparmor=unconfined  # AppArmor
```

---

## What's Inside the Image

### labwc image (`DESKTOP=labwc`, default)

| Component  | Purpose                                                     |
| ---------- | ----------------------------------------------------------- |
| `lumen`    | The compositor/streamer binary                              |
| `labwc`    | Inner Wayland compositor (the desktop you stream)           |
| `xwayland` | XWayland bridge for X11 apps                                |
| `firefox`  | Browser — auto-started by labwc on launch                   |
| `foot`     | Terminal emulator (available in the labwc right-click menu) |
| `pipewire` | Audio server for audio capture                              |

### KDE image (`DESKTOP=kde`)

| Component      | Purpose                                       |
| -------------- | --------------------------------------------- |
| `lumen`        | The compositor/streamer binary                |
| `kwin_wayland` | KDE window manager / inner Wayland compositor |
| `plasmashell`  | KDE Plasma desktop shell                      |
| `xwayland`     | XWayland bridge for X11 apps                  |
| `firefox`      | Browser — auto-started on launch              |
| `konsole`      | KDE terminal emulator                         |
| `pipewire`     | Audio server for audio capture                |

### Hyprland image

The Hyprland image is a **mirror target**, built from source rather than pulled
from the registry. It is different in kind from the other two: it does **not** run
Lumen-managed streaming. It boots a real Hyprland 0.57 desktop and *waits* to be
mirrored by Lumen's existing-desktop mode (`lumen --output <OUTPUT>`), which is
how the workspace-switching (**Spaces** sidebar) feature is exercised end to end.

| Component    | Purpose                                                        |
| ------------ | -------------------------------------------------------------- |
| `hyprland`   | Hyprland 0.57 compositor (the desktop being mirrored)          |
| `weston`     | Provides the Wayland/nested backend path for rendering         |
| `mesa`       | GPU/render stack                                                |
| `pipewire`   | Audio server                                                    |
| `lumen`      | Present, but not started by the entrypoint (it runs outside)   |

Build and run it from source — see [`docker/hyprland/README.md`](../../docker/hyprland/README.md)
for the full guide, including the nested-under-host-session and dedicated-GPU
options. Short version:

```bash
podman build -f docker/Dockerfile.hyprland -t lumen:hyprland .

# Nested under a host Wayland session (--userns=keep-id maps the container user
# to your host user so it can write the host's $XDG_RUNTIME_DIR):
podman run -d --name hypr \
    -e XDG_RUNTIME_DIR=/run/user/1000 -e WAYLAND_DISPLAY=wayland-0 \
    -v /run/user/1000:/run/user/1000:z -v /dev/dri:/dev/dri:z \
    --userns=keep-id \
    lumen:hyprland
```

Then attach from the host (or a sibling container):

```bash
lumen --output <OUTPUT> --browser-origin https://...
```

{: .warning }
Hyprland needs either a GPU or a host Wayland session to nest into; there is no
software-rendering fallback (aquamarine requires a DRM/GBM allocator). On a
headless machine with neither, the compositor will not start.
