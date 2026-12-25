#!/usr/bin/env bash
# Launch the e2e motion fixture against the CURRENTLY running lumen compositor.
#
# The fixture connects to a PID-named Wayland socket (wayland-lumen-<pid>), so
# it must be (re)launched after every `systemctl restart lumen@...` — otherwise
# it points at a dead socket and produces no captured motion. This helper reads
# the live PID, kills any stale fixture instances, and starts a fresh one.
#
# Usage: scripts/with-motion-fixture.sh          # launch in background, return
#        (the fixture keeps running until killed or lumen restarts)
set -euo pipefail

# Override LUMEN_UNIT if the service is named differently (e.g. lumen@user.service).
LUMEN_UNIT="${LUMEN_UNIT:-lumen@user.service}"
FIXTURE_BIN="${FIXTURE_BIN:-$HOME/Projects/lumen/target/release/lumen-e2e-fixture}"
LOG="${FIXTURE_LOG:-/tmp/e2e-fixture-motion.log}"

pid="$(systemctl show -p MainPID --value "$LUMEN_UNIT")"
if [ -z "$pid" ] || [ "$pid" = "0" ]; then
    echo "lumen service $LUMEN_UNIT has no MainPID; is it running?" >&2
    exit 1
fi
socket="/run/user/$(id -u)/wayland-lumen-$pid"
if [ ! -S "$socket" ]; then
    echo "expected socket $socket not found" >&2
    exit 1
fi

# Kill stale fixture instances (match the binary path, not our own shell).
for p in $(pgrep -f "$FIXTURE_BIN" || true); do
    kill "$p" 2>/dev/null || true
done
sleep 0.5

WAYLAND_DISPLAY="wayland-lumen-$pid" \
XDG_RUNTIME_DIR="/run/user/$(id -u)" \
    setsid "$FIXTURE_BIN" --timer >"$LOG" 2>&1 </dev/null &
disown || true

echo "fixture launched against lumen PID $pid (socket $socket); log: $LOG"