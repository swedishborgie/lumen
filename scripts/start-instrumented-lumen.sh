#!/usr/bin/env bash
# Start instrumented lumen + fixture for local e2e coverage runs.
#
# Mirrors the CI `coverage-e2e` job (direct mode): builds the lumen and
# fixture binaries with -C instrument-coverage, starts PipeWire if available,
# launches both under LLVM_PROFILE_FILE, and waits for the signaling endpoint.
# Run the e2e suite against it with:
#
#   LUMEN_E2E_MODE=direct cargo test -p lumen-e2e --test e2e -- \
#     --ignored --nocapture --test-threads=1
#
# Then stop lumen + fixture gracefully so their profraws flush. SIGINT
# triggers lumen's graceful-shutdown path; match on the --auth flag so this
# shell's own command line never matches the pattern:
#
#   pkill -INT -f 'lumen --auth'; pkill -f 'lumen-e2e-fixture'
#
# Usage: start-instrumented-lumen.sh [events-path]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

EVENTS="${1:-/tmp/lumen-e2e-fixture-events.jsonl}"
COV_TARGET="$REPO_ROOT/target/llvm-cov-target"
FIXTURE_BIN="$COV_TARGET/debug/lumen-e2e-fixture"
LUMEN_BIN="$COV_TARGET/debug/lumen"
PF="$COV_TARGET/e2d-%p.profraw"

# ── Build instrumented binaries ────────────────────────────────────────────────
echo "==> Building instrumented lumen + fixture (this recompiles the workspace)..."
RUSTFLAGS="-C instrument-coverage" cargo build \
    --target-dir "$COV_TARGET" \
    -p lumen --bin lumen \
    -p lumen-e2e-fixture --bin lumen-e2e-fixture

# ── PipeWire (best effort: audio e2e tests need it, everything else doesn't) ──
if command -v pipewire &>/dev/null && ! pw-cli ls Node >/dev/null 2>&1; then
    echo "==> Starting PipeWire stack..."
    pipewire & sleep 2
    pipewire-pulse & sleep 1 || true
    command -v wireplumber &>/dev/null && { wireplumber & sleep 2; } || true
fi

# ── Clean state from previous runs ─────────────────────────────────────────────
rm -f "$EVENTS" /tmp/lumen-cov.log /tmp/fixture.log "$COV_TARGET"/e2d-*.profraw

# ── Fixture: continuous animation client (timer mode) ──────────────────────────
echo "==> Starting fixture..."
LLVM_PROFILE_FILE="$PF" setsid "$FIXTURE_BIN" \
    --events "$EVENTS" --timer </dev/null >/tmp/fixture.log 2>&1 &
sleep 1

# ── Instrumented lumen, auth none, fixture as only client ──────────────────────
echo "==> Starting instrumented lumen..."
LLVM_PROFILE_FILE="$PF" LUMEN_NO_LAUNCH_FILTER=true setsid "$LUMEN_BIN" \
    --auth none \
    --launch "$FIXTURE_BIN --events $EVENTS --timer" </dev/null >/tmp/lumen-cov.log 2>&1 &

# ── Wait for the signaling endpoint ────────────────────────────────────────────
echo "==> Waiting for http://127.0.0.1:8080/ ..."
for i in $(seq 1 60); do
    if curl -sf -o /dev/null --max-time 2 http://127.0.0.1:8080/; then
        echo "==> REACHABLE after ${i}s"
        echo ""
        echo "Run the e2e suite against it:"
        echo "  LUMEN_E2E_MODE=direct cargo test -p lumen-e2e --test e2e -- \\"
        echo "    --ignored --nocapture --test-threads=1"
        echo ""
        echo "When done, flush profiles with:"
        echo "  pkill -INT -f 'lumen --auth'; pkill -f 'lumen-e2e-fixture'"
        exit 0
    fi
    sleep 1
done
echo "NOT_REACHABLE — last 20 lines of /tmp/lumen-cov.log:" >&2
tail -20 /tmp/lumen-cov.log || true
exit 1