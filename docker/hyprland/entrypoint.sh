#!/bin/sh
# Entrypoint for the lumen-hyprland test image.
#
# Starts a GPU-backed Hyprland session in the foreground and keeps it alive so
# `lumen --hyprland-output <OUTPUT>` can attach as a Wayland client. The
# Hyprland IPC socket lives under $XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/,
# which the lumen spaces picker discovers from the process environment — when
# running lumen *inside* this container, source /tmp/hyprland.env (written by
# this script) first.
#
# Requires: --device /dev/dri (aquamarine's DRM allocator needs a real GPU or
# render node). Runs as root because libseat/logind session management in a
# bare container is not available to unprivileged users; this mirrors how the
# project's e2e containers run.
set -eu

export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp/lumen-hypr-runtime}"
mkdir -p "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR" 2>/dev/null || true

# seatd grants the DRM backend access to the GPU via libseat. Without it,
# aquamarine fails with "No backend was able to open a seat".
if command -v seatd >/dev/null 2>&1 && [ ! -S /run/seatd.sock ]; then
    seatd > /tmp/seatd.log 2>&1 &
    sleep 0.5
fi

echo "[entrypoint] starting Hyprland" >&2

# Start Hyprland in the background so we can record its instance signature,
# then wait on it in the foreground (container lifetime == session lifetime).
# Note the `--`: start-hyprland only forwards args after it to Hyprland, and
# --i-am-really-stupid skips the root check (a container is not a login seat).
start-hyprland -- --i-am-really-stupid > /tmp/hyprland.log 2>&1 &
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