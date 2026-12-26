# lumen desktop images

Container images that run a full Linux desktop (Wayland compositor + Firefox) so
lumen can stream it to a browser at `http://localhost:8080`. Three desktop
variants are offered, all built from the same shared builder stage:

| Variant   | Compositor            | Base    | Dockerfile              | Image tag      |
| --------- | --------------------- | ------- | ----------------------- | -------------- |
| **labwc** | labwc (wlroots)       | Ubuntu  | `Dockerfile.labwc`      | `lumen:labwc`  |
| **KDE**   | KDE Plasma 6 (kwin)   | Ubuntu  | `Dockerfile.kde`        | `lumen:kde`    |
| **Hyprland** | Hyprland 0.57      | Arch    | `Dockerfile.hyprland`   | `lumen:hyprland` |

All images run as a **non-root** `user` (uid 1000) and share the same
entrypoint, runtime dependencies, and build pipeline — only the desktop packages
and config differ.

## Architecture

The Rust compile is shared: **`Dockerfile.builder`** carries the `planner` +
`builder` stages (Rust toolchain, `cargo chef prepare`/`cook` to cache
dependencies from `Cargo.lock`, then compiles `lumen` and `lumen-e2e-fixture`).
Each **`Dockerfile.<variant>`** is runtime-only: it installs the variant's
desktop packages on a clean base and copies the finished binaries out of the
shared builder via a named build context. Build one image per variant with two
steps (the builder is cached, so only the first pays for the compile):

```sh
podman build --target builder -f docker/Dockerfile.builder -t lumen-builder:latest .
podman build -f docker/Dockerfile.labwc -t lumen:labwc .
```

Each variant's runtime stage is `FROM lumen-builder:latest`, so the binaries are
copied out of the locally built builder image — no registry pull, no second
Rust compile. The builder image must exist before building a variant (the two
steps above do that; `docker/smoke-test.sh` automates both).

`docker/smoke-test.sh` does both steps for you. The cargo-chef dependency layer
is keyed on `Cargo.lock`, so the expensive compile happens once per lockfile
change, not once per variant. The runtime stage starts from clean Ubuntu/Arch
and only copies binaries out, so images stay ~1–2 GB instead of shipping the
whole toolchain.

This replaces the old monolithic `docker/Dockerfile` + `Dockerfile.packages`.

## Build

From the repo root (the COPY paths are relative to the context):

```sh
podman build -f docker/Dockerfile.labwc    -t lumen:labwc     .
podman build -f docker/Dockerfile.kde      -t lumen:kde       .
podman build -f docker/Dockerfile.hyprland -t lumen:hyprland  .
```

## Run

Each image launches its desktop and streams it at `http://localhost:8080`.
GPU passthrough is optional — add `-v /dev/dri:/dev/dri:z` (or `--device
/dev/dri`) for hardware acceleration; without it lumen falls back to the CPU
(x264/pixman) path.

### labwc

```sh
podman run -d --name lumen-labwc -p 8080:8080 \
  -v /dev/dri:/dev/dri:z \
  lumen:labwc
```

Open `http://localhost:8080` — labwc runs, Firefox autostarts, lumen streams it.
Right-click on the desktop for the labwc menu (terminal via `foot`).

### KDE Plasma

```sh
podman run -d --name lumen-kde -p 8080:8080 \
  -v /dev/dri:/dev/dri:z \
  lumen:kde
```

KDE Plasma 6 (kwin_wayland + plasmashell) runs with screen-locking disabled and
a pre-seeded config for headless/container use. See `Dockerfile.kde` for the
tunings applied (kwinrc, autostart script, startkderc).

### Hyprland

Hyprland is used to exercise lumen's **existing-desktop mirroring** mode
(`lumen --output <OUTPUT>`), so its container *is* the desktop being mirrored —
it does not run lumen itself. See [`hyprland/README.md`](./hyprland/README.md)
for the full guide. Short version:

```sh
# Nested under a host session (works on any desktop machine):
podman run -d --name hypr \
  -e XDG_RUNTIME_DIR=/run/user/1000 -e WAYLAND_DISPLAY=wayland-0 \
  -v /run/user/1000:/run/user/1000:z -v /dev/dri:/dev/dri:z \
  --userns=keep-id \
  lumen:hyprland

# Then attach from the host:
lumen --output <OUTPUT> --browser-origin https://...
```

## Non-root execution

All three images run as a non-root `user` by default. The one wrinkle is the
Hyprland **nested** mode, which needs to write into the host session's
`$XDG_RUNTIME_DIR` (owned by your host user). Run it with `--userns=keep-id` so
the container's `user` maps to your host user — see `hyprland/README.md`.

## SELinux / AppArmor note

On SELinux hosts (e.g. Fedora, NixOS with SELinux), bind mounts of host
directories need the `:z`/`:Z` label suffix, as shown above. On AppArmor hosts
this is generally not required.

## Ports

| Port            | Proto | Purpose                          |
| --------------- | ----- | -------------------------------- |
| 8080            | tcp   | lumen HTTP + WebSocket media/signaling |
| 3478            | udp/tcp | embedded TURN (control + relay) — WebRTC mode only |
| 50000–50010     | udp   | TURN relay data range — WebRTC mode only |

## Transport: WebSocket by default

The images enable the **WebSocket transport** (`LUMEN_WS_DEFAULT=1`) so media
works through Kubernetes ingress, load balancers, and reverse proxies that
cannot carry UDP. Only port 8080 is needed in that mode; the TURN ports below
are unused.

To use WebRTC with the embedded TURN server instead (e.g. `--network host` on a
LAN where ICE/UDP works), override at run time:

```sh
podman run -d --name lumen-labwc -p 8080:8080 -p 3478:3478/udp \
  -e LUMEN_WS_DEFAULT=0 lumen:labwc
```

## E2E smoke test

The images include `lumen-e2e-fixture`, a deterministic Wayland client used by
CI to verify the stream without a real desktop session:

```sh
podman run --rm --network host \
  -e E2E_NO_COMPOSITOR=1 -e E2E_FIXTURE_TIMER=1 \
  lumen:labwc --no-launch-filter
```

This is what the `docker-e2e` CI job runs.