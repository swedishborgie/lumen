#!/usr/bin/env python3
"""Phase 0/1 baseline runner for Lumen profiling.

Clears stale traces, drives the headless-Chrome CDP rig against a running
Lumen server, then prints the per-hop latency / pacing analysis. This is the
repeatable measurement entry point used to compare tuning experiments.

Usage:
    run-baseline.py [--url URL] [--duration MS] [--port PORT]
                    [--token-file PATH] [--label NAME]

Requires: node + ws (for the rig), python3 (for analysis), and a Lumen server
already running with LUMEN_PROFILE=1. The API bearer token must be readable at
--token-file (default /tmp/lumen-api-token.txt).
"""
import argparse
import glob
import os
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
RIG = os.path.join(HERE, "profile-headless.mjs")
ANALYZE = os.path.join(HERE, "analyze-profile.py")
PROFILE_DIR = "/tmp/lumen-profile"


# NOTE: we intentionally do NOT delete trace files here. The compositor's
# frame-trace drainer holds an open append handle to frames-<pid>.jsonl for the
# life of the service; deleting it unlinks the inode and all subsequent writes
# vanish into a deleted file. Instead we snapshot line counts before the run and
# analyze only the delta afterwards.


def snapshot_line_counts():
    counts = {}
    for path in glob.glob(os.path.join(PROFILE_DIR, "frames-*.jsonl")) + \
                glob.glob(os.path.join(PROFILE_DIR, "browser-*.jsonl")):
        try:
            with open(path, "r", encoding="utf-8", errors="replace") as fh:
                counts[path] = sum(1 for _ in fh)
        except OSError:
            counts[path] = 0
    return counts


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--url", default="https://localhost:8443")
    ap.add_argument("--duration", type=int, default=30000, help="ms to hold the session")
    ap.add_argument("--port", type=int, default=9222, help="chrome remote-debugging port")
    ap.add_argument("--token-file", default="/tmp/lumen-api-token.txt")
    ap.add_argument("--label", default=None, help="optional label echoed before analysis")
    ap.add_argument("--repeats", type=int, default=1,
                    help="run the rig N times back-to-back. Headless Chrome tears "
                         "down WebRTC sessions after a few seconds (WS close 1006), "
                         "so repeated short captures accumulate more frames than one "
                         "long session. Per-frame latency is segment-independent, so "
                         "pooling is statistically valid.")
    ap.add_argument("--width", type=int, default=1280)
    ap.add_argument("--height", type=int, default=720)
    ap.add_argument("--fps", type=float, default=None,
                    help="request this fps live via request_settings after connect "
                         "(encoder reinitializes at the new rate; no service restart)")
    args = ap.parse_args()

    if not os.path.exists(RIG):
        print(f"rig not found: {RIG}", file=sys.stderr)
        sys.exit(1)
    if not os.path.exists(args.token_file):
        print(f"token file not found: {args.token_file}", file=sys.stderr)
        sys.exit(1)

    before = snapshot_line_counts()
    total_before = sum(before.values())
    print(f"[baseline] pre-existing trace lines: {total_before} (not deleting; "
          f"drainer holds open handles)", flush=True)
    if args.label:
        print(f"[baseline] label: {args.label}", flush=True)

    t0 = time.time()
    for rep in range(1, args.repeats + 1):
        cmd = [
            "node", RIG,
            "--url", args.url,
            "--token-file", args.token_file,
            "--duration", str(args.duration),
            "--port", str(args.port),
            "--width", str(args.width),
            "--height", str(args.height),
            "--ignore-tls",
        ]
        if args.fps:
            cmd += ["--fps", str(args.fps)]
        if args.repeats > 1:
            print(f"[baseline] --- repeat {rep}/{args.repeats} ---", flush=True)
        rig = subprocess.run(cmd, capture_output=True, text=True)
        # Surface the rig's own summary lines (skip the chatty [state] polling).
        for line in rig.stdout.splitlines():
            if line.startswith("[rig]") or "connected=" in line or "diagnostics" in line:
                print(line, flush=True)
        if rig.returncode != 0:
            print(f"[baseline] rig exited {rig.returncode}", file=sys.stderr)
            print(rig.stderr[-2000:], file=sys.stderr)
    elapsed = time.time() - t0

    after = snapshot_line_counts()
    new_frames = 0
    new_browser = 0
    for path, n in after.items():
        delta = n - before.get(path, 0)
        if "frames-" in path:
            new_frames += delta
        else:
            new_browser += delta

    frames = glob.glob(os.path.join(PROFILE_DIR, "frames-*.jsonl"))
    browser = glob.glob(os.path.join(PROFILE_DIR, "browser-*.jsonl"))
    if new_frames == 0 and new_browser == 0:
        print("[baseline] NO new trace lines — session likely did not connect.",
              file=sys.stderr)
        sys.exit(2)

    print(f"\n[baseline] rig finished in {elapsed:.0f}s; NEW this run: "
          f"{new_frames} frame lines, {new_browser} browser lines "
          f"(files on disk: {len(frames)} frames, {len(browser)} browser)\n", flush=True)
    acmd = ["python3", ANALYZE, "--dir", PROFILE_DIR]
    subprocess.run(acmd)


if __name__ == "__main__":
    main()