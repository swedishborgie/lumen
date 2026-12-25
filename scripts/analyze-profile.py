#!/usr/bin/env python3
"""Analyze Lumen profiling traces (frames-*.jsonl + browser-*.jsonl).

Computes per-hop latency percentiles and frame pacing variance so a Phase 0
baseline can be compared against tuning experiments. Reads the JSONL files
produced by the instrumented compositor (LUMEN_PROFILE=1) and the browser
stats logger (?profile=1), joined on wall-clock time.

Usage:
    analyze-profile.py [--dir /tmp/lumen-profile] [--frames FILE] [--browser FILE]

All times are microseconds unless a field name ends in _ms (milliseconds).
"""
import argparse
import glob
import json
import os
import statistics
import sys


def newest(pattern_dir, prefix):
    """Return the most recently modified <prefix>*.jsonl in pattern_dir."""
    cand = glob.glob(os.path.join(pattern_dir, f"{prefix}-*.jsonl"))
    if not cand:
        return None
    return max(cand, key=os.path.getmtime)


def load_jsonl(path):
    rows = []
    with open(path, "r", encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if not line:
                continue
            try:
                rows.append(json.loads(line))
            except json.JSONDecodeError:
                continue
    return rows


def pct(values, p):
    """Linear-interpolated percentile (p in 0..100). Empty -> None."""
    if not values:
        return None
    s = sorted(values)
    if len(s) == 1:
        return float(s[0])
    k = (len(s) - 1) * (p / 100.0)
    f = int(k)
    c = min(f + 1, len(s) - 1)
    if f == c:
        return float(s[f])
    return s[f] + (s[c] - s[f]) * (k - f)


def summarize(name, values):
    if not values:
        print(f"  {name:<28} (no samples)")
        return
    vals = [float(v) for v in values]
    mean = statistics.fmean(vals)
    stdev = statistics.pstdev(vals) if len(vals) > 1 else 0.0
    print(
        f"  {name:<28} n={len(vals):<4} "
        f"min={min(vals):>9.1f} p50={pct(vals,50):>9.1f} p95={pct(vals,95):>9.1f} "
        f"p99={pct(vals,99):>9.1f} max={max(vals):>9.1f} "
        f"mean={mean:>9.1f} sd={stdev:>8.1f}"
    )


# Gaps larger than this (ms) are treated as session boundaries (inter-run /
# reconnect pauses) and excluded from pacing deltas, so a multi-window capture
# reports steady-state cadence instead of being skewed by the pauses between
# captures.
SEGMENT_GAP_MS = 200.0


def split_segments(timestamps_ms, gap_ms=SEGMENT_GAP_MS):
    """Split sorted timestamps into contiguous runs separated by gaps > gap_ms."""
    ts = sorted(timestamps_ms)
    if not ts:
        return []
    segs = [[ts[0]]]
    for t in ts[1:]:
        if t - segs[-1][-1] > gap_ms:
            segs.append([t])
        else:
            segs[-1].append(t)
    return segs


def pacing_stats(timestamps_ms):
    """Inter-frame arrival deltas in ms, computed within contiguous segments.

    Returns (deltas, cv%, p50, p95, mean). Deltas that span a session boundary
    (gap > SEGMENT_GAP_MS) are dropped so pooled multi-window captures report
    true steady-state cadence. When multiple segments exist, per-segment cv is
    averaged to avoid a single short segment dominating.
    """
    if len(timestamps_ms) < 2:
        return None
    segs = split_segments(timestamps_ms)
    deltas = []
    cvs = []
    for seg in segs:
        d = [b - a for a, b in zip(seg, seg[1:]) if b >= a]
        if not d:
            continue
        deltas.extend(d)
        if len(d) > 1:
            m = statistics.fmean(d)
            sd = statistics.pstdev(d)
            if m > 0:
                cvs.append(sd / m * 100.0)
    if not deltas:
        return None
    mean = statistics.fmean(deltas)
    sd = statistics.pstdev(deltas) if len(deltas) > 1 else 0.0
    # Prefer the average of per-segment cv (more robust to one bad segment);
    # fall back to pooled cv when there's only a single segment.
    cv = statistics.fmean(cvs) if cvs else (sd / mean * 100.0 if mean > 0 else 0.0)
    return deltas, cv, pct(deltas, 50), pct(deltas, 95), mean


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--dir", default="/tmp/lumen-profile")
    ap.add_argument("--frames", help="explicit frames-*.jsonl path")
    ap.add_argument("--browser", help="explicit browser-*.jsonl path")
    ap.add_argument("--since", type=int, default=None,
                    help="only include records with wall_ms >= this (epoch ms)")
    ap.add_argument("--until", type=int, default=None,
                    help="only include records with wall_ms <= this (epoch ms)")
    args = ap.parse_args()

    frames_path = args.frames or newest(args.dir, "frames")
    browser_path = args.browser or newest(args.dir, "browser")

    if not frames_path and not browser_path:
        print("No trace files found.", file=sys.stderr)
        sys.exit(1)

    def in_window(rec):
        w = rec.get("wall_ms")
        if w is None:
            return True
        if args.since is not None and w < args.since:
            return False
        if args.until is not None and w > args.until:
            return False
        return True

    if frames_path:
        frames_all = load_jsonl(frames_path)
        frames = [f for f in frames_all if in_window(f)]
        window_note = ""
        if args.since or args.until:
            window_note = f" [window since={args.since} until={args.until}]"
        print(f"=== Compositor frame trace: {frames_path} "
              f"({len(frames)} frames{window_note}) ===")
        if frames:
            keyframes = [f for f in frames if f.get("keyframe")]
            inters = [f for f in frames if not f.get("keyframe")]

            def col(field, subset=None):
                src = frames if subset is None else subset
                return [f[field] for f in src if field in f]

            summarize("capture_send_us (all)", col("capture_send_us"))
            summarize("capture_send_us (inter)", col("capture_send_us", inters))
            summarize("encode_start_us", col("encode_start_us"))
            summarize("encode_us (all)", col("encode_us"))
            summarize("encode_us (keyframe)", col("encode_us", keyframes))
            summarize("encode_us (inter)", col("encode_us", inters))
            summarize("push_done_us", col("push_done_us"))
            sizes = [f.get("size_bytes", 0) for f in frames]
            print(
                f"  frame sizes: min={min(sizes)} med={int(pct(sizes,50))} "
                f"max={max(sizes)} bytes; keyframes={len(keyframes)}"
            )
            # Capture-side pacing (when frames entered the pipeline).
            wall = [f["wall_ms"] for f in frames]
            n_seg = len(split_segments(wall))
            ps = pacing_stats(wall)
            if ps:
                deltas, cv, p50, p95, mean = ps
                fps = 1000.0 / mean if mean > 0 else 0.0
                seg_note = f" across {n_seg} segment(s)" if n_seg > 1 else ""
                print(
                    f"  capture pacing{seg_note}: mean_gap={mean:.2f}ms "
                    f"(~{fps:.1f} fps) p50={p50:.2f} p95={p95:.2f} cv={cv:.1f}%"
                )

    if browser_path:
        raw_all = load_jsonl(browser_path)
        raw = [r for r in raw_all if in_window(r)]
        # Each row has wall_ms + a nested JSON "sample" string.
        samples = []
        for row in raw:
            s = row.get("sample")
            if isinstance(s, str):
                try:
                    s = json.loads(s)
                except json.JSONDecodeError:
                    continue
            if isinstance(s, dict):
                samples.append((row.get("wall_ms"), s))
        print(f"\n=== Browser stats: {browser_path} ({len(samples)} samples) ===")
        decoded_rates = []
        for wall_ms, s in samples:
            fps = s.get("fps")
            if fps is not None:
                decoded_rates.append(fps)
        summarize("decode fps", decoded_rates)
        for field, unit in [
            ("interFrameDelayMs", "ms"),
            ("jitterBufferDelayMs", "ms"),
            ("frameDelayMs", "ms"),
            ("decodeMsPerFrame", "ms"),
        ]:
            vals = [s[field] for _, s in samples if s.get(field) is not None]
            summarize(field, vals)
        # Dropped / lost totals over the window.
        first = samples[0][1] if samples else {}
        last = samples[-1][1] if samples else {}
        for key in ("framesDropped", "packetsLost", "nackCount", "pliCount"):
            a = first.get(key)
            b = last.get(key)
            if isinstance(a, (int, float)) and isinstance(b, (int, float)):
                print(f"  {key}: window total = {b - a}")
        # Browser-side decoded-frame pacing.
        dec_wall = [w for w, s in samples if s.get("framesDecoded") is not None]
        if len(dec_wall) >= 2:
            gaps = [b - a for a, b in zip(dec_wall, dec_wall[1:]) if b >= a]
            mean_gap = statistics.fmean(gaps)
            print(
                f"  stats sample cadence: mean={mean_gap:.0f}ms "
                f"(n={len(gaps)} intervals)"
            )

    if not frames_path:
        print("\n(no compositor frame trace available)", file=sys.stderr)


if __name__ == "__main__":
    main()