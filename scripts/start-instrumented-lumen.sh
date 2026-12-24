#!/bin/bash
# Start instrumented lumen + fixture for e2e coverage runs.
# Usage: start-instrumented-lumen.sh [events-path]
set -u
cd /home/mpowers/Projects/lumen

FIXTURE_BIN="$PWD/target/llvm-cov-test/debug/lumen-e2e-fixture"
LUMEN_BIN="$PWD/target/llvm-cov-test/debug/lumen"
EVENTS="${1:-/tmp/lumen-e2e-fixture-events.jsonl}"
PF="/home/mpowers/Projects/lumen/target/llvm-cov-test/llvm-cov-target/lumen-e2d-%p.profraw"

rm -f "$EVENTS" /tmp/lumen-cov.log /tmp/fixture.log
rm -f /home/mpowers/Projects/lumen/target/llvm-cov-test/llvm-cov-target/lumen-e2d-*.profraw

# Fixture: continuous animation client.
LLVM_PROFILE_FILE="$PF" setsid "$FIXTURE_BIN" --events "$EVENTS" --timer </dev/null >/tmp/fixture.log 2>&1 &
sleep 1

# Instrumented lumen, auth none, fixture as only client.
LLVM_PROFILE_FILE="$PF" LUMEN_NO_LAUNCH_FILTER=true setsid "$LUMEN_BIN" \
  --auth none \
  --launch "$FIXTURE_BIN --events $EVENTS --timer" </dev/null >/tmp/lumen-cov.log 2>&1 &

# Wait for reachability.
for i in $(seq 1 60); do
  if curl -sf -o /dev/null --max-time 2 http://127.0.0.1:8080/; then
    echo "REACHABLE after ${i}s"
    exit 0
  fi
  sleep 1
done
echo "NOT_REACHABLE"
tail -20 /tmp/lumen-cov.log
exit 1