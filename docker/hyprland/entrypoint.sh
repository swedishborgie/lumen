#!/bin/sh
# Entrypoint for the lumen Hyprland test image.
#
# This container's job is to *be* a real Hyprland desktop that lumen mirrors
# with `lumen --output <OUTPUT>` — it does not run lumen itself. Start it, then
# attach from the host (or a sibling container) with:
#
#   lumen --output <OUTPUT> --browser-origin https://...
#
# The Hyprland IPC socket lives under $XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/;
# lumen's workspace picker discovers it from HYPRLAND_INSTANCE_SIGNATURE in the
# environment. When running lumen *inside* this container, source
# /tmp/hyprland.env (written by this script) first.
#
# GPU / nesting modes (see docker/hyprland/README.md):
#   - Nested under a host session (default-friendly): set XDG_RUNTIME_DIR +
#     WAYLAND_DISPLAY to a host session and mount /dev/dri; aquamarine's Wayland
#     backend nests in.
#   - Dedicated GPU: --device /dev/dri; the DRM backend needs an idle GPU.
set -eu

export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp/lumen-hypr-runtime}"
mkdir -p "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR" 2>/dev/null || true

echo "[entrypoint] starting Hyprland" >&2

# Run the hyprland binary directly. `start-hyprland` installs a watchdog that
# kills the session after a few seconds, which is not what we want for a test
# target. Start it in the background so we can record its instance signature, then
# wait on it in the foreground (container lifetime == session lifetime).
#
# --i-am-really-stupid skips Hyprland's superuser check; only needed when the
# container runs as root (the image defaults to non-root 'user').
HYPR_ARGS=""
if [ "$(id -u)" = "0" ]; then
    HYPR_ARGS="--i-am-really-stupid"
fi
# shellcheck disable=SC2086
hyprland $HYPR_ARGS > /tmp/hyprland.log 2>&1 &
HYPR_PID=$!

# Wait for the instance signature to appear, then record it so lumen (or a test
# harness exec'd into this container) can find the IPC socket.
i=0
while [ ! -d "$XDG_RUNTIME_DIR/hypr" ] && [ $i -lt 100 ]; do
    sleep 0.1
    i=$((i + 1))
done

SIG="$(ls "$XDG_RUNTIME_DIR/hypr" 2>/dev/null | head -n1 || true)"
if [ -n "$SIG" ]; then
    {
        echo "HYPRLAND_INSTANCE_SIGNATURE=$SIG"
        echo "XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR"
    } > /tmp/hyprland.env
    echo "[entrypoint] hyprland instance: $SIG" >&2
else
    echo "[entrypoint] WARNING: no Hyprland instance signature after 10s; check /tmp/hyprland.log" >&2
fi

wait "$HYPR_PID"