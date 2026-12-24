# syntax=docker/dockerfile:1
#
# Hyprland desktop image for testing lumen's existing-desktop mirroring mode
# (`lumen --hyprland-output <OUTPUT>`).
#
# This image runs a *real* Hyprland compositor inside the container. Lumen
# attaches to it as a Wayland client: it binds wl_output + zwlr_screencopy and
# injects input through the virtual-keyboard/virtual-pointer protocols, then
# switches workspaces over Hyprland's own IPC socket. None of that requires a
# physical GPU — software rendering (llvmpipe) is enough for the screencopy
# path, so this image deliberately does NOT install Mesa DRI drivers beyond
# what llvmpipe needs.
#
# Build:
#   podman build -t lumen-hyprland -f docker/hyprland/Dockerfile .
#
# Run (lumen attaches from outside via `--hyprland-output`, or run it inside):
#   podman run --rm -d --name hypr \
#     --device /dev/dri \
#     -v /tmp/hypr-test:/tmp/lumen-hypr-runtime:z \
#     localhost/lumen-hyprland
#
# The runtime dir must be host-writable (chmod 1777) and SELinux-shared (:z)
# when a host process needs to reach the Hyprland IPC socket. When running
# lumen inside the container, source /tmp/hyprland.env first so
# HYPRLAND_INSTANCE_SIGNATURE and XDG_RUNTIME_DIR match the session (the
# spaces picker needs both).

FROM docker.io/archlinux:latest

ENV LANG=C.UTF-8
ENV LC_ALL=C.UTF-8

# ── Runtime packages ─────────────────────────────────────────────────────────
# hyprland pulls its own runtime deps; the rest covers the browser, audio,
# fonts, and the software GL stack llvmpipe needs inside a container.
RUN pacman -Syy --needed --noconfirm \
        hyprland \
        mesa-utils \
        # ── Browser for in-container smoke tests (skip: huge download) ────────
        # firefox \
        # ── Audio ─────────────────────────────────────────────────────────────
        pipewire \
        pipewire-pulse \
        wireplumber \
        # ── Fonts (Hyprland renders text via pango) ───────────────────────────
        ttf-dejavu \
        ttf-liberation \
        fontconfig \
        # ── Utilities ─────────────────────────────────────────────────────────
        iproute2 \
        procps-ng \
        which \
    && pacman -Scc --noconfirm

# ── User (render/video groups so aquamarine's DRM allocator can open the host
# GPU nodes passed in with --device /dev/dri; the entrypoint still runs as root
# because libseat session management needs it in a bare container) ────────────
RUN useradd -m -s /bin/bash -G render,video user

# ── Hyprland config ──────────────────────────────────────────────────────────
# Minimal software-rendered config with named workspaces so the lumen spaces
# picker has something to switch between.
COPY docker/hyprland/hyprland.conf /home/user/.config/hypr/hyprland.conf
RUN mkdir -p /home/user/.cache && chown -R user:user /home/user

# ── Entrypoint ───────────────────────────────────────────────────────────────
# Copy paths are relative to the build context — build from the repo root:
#   podman build -t lumen-hyprland -f docker/hyprland/Dockerfile .
COPY docker/hyprland/entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh

# Defaults to a dir the container user owns; override with -e XDG_RUNTIME_DIR=...
# when sharing it with a host process (then make sure it is writable, e.g. 1777).
ENV XDG_RUNTIME_DIR=/tmp/lumen-hypr-runtime
ENV XDG_CACHE_HOME=/home/user/.cache

EXPOSE 8080

ENTRYPOINT ["/entrypoint.sh"]