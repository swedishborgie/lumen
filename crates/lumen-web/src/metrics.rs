//! Server-side metrics streamed to the browser performance overlay.
//!
//! `ServerMetrics` is serialized as JSON and sent over the signaling WebSocket
//! to any connected browser that has the performance overlay open.  The data
//! is published into `tokio::sync::watch` channels so the encoder hot-path
//! never blocks or allocates on the write side.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::Serialize;

/// Fixed-bucket histogram over microsecond values, lock-free on the write side.
///
/// Buckets are geometric (powers of two scaled by `SCALE`); `record()` is a
/// single atomic increment per sample so it is safe to call from the encoder
/// hot path. `snapshot()` drains the counters into p50/p95/max estimates plus
/// the raw bucket counts, and resets the accumulator for the next window.
///
/// Shared via [`Arc`] inside [`EncoderMetrics`]: every clone pushed into the
/// watch channel points at the same accumulator, so a single `snapshot()`
/// caller drains the window for everyone.
#[derive(Default, Debug)]
pub struct LatencyHistogram {
    /// Bucket counts. Index = floor(log2(value_us / SCALE)) + 1, clamped.
    buckets: [AtomicU64; BUCKETS],
    total: AtomicU64,
}

/// Bucket count: values up to 2^23·SCALE µs (~80 s) fit exactly.
const BUCKETS: usize = 24;
/// Smallest bucket edge in µs (bucket 1 counts values in [SCALE, 2·SCALE)).
const SCALE: u64 = 100;

impl LatencyHistogram {
    /// Record one sample (µs). Values above the top bucket clamp into it.
    pub fn record(&self, value_us: u64) {
        let idx = bucket_index(value_us);
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        self.total.fetch_add(1, Ordering::Relaxed);
    }

    /// Number of samples recorded since the last `snapshot()`.
    pub fn count(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Drain into a [`HistogramSnapshot`] and reset all counters.
    pub fn snapshot(&self) -> HistogramSnapshot {
        let mut counts = [0u64; BUCKETS];
        for (i, b) in self.buckets.iter().enumerate() {
            counts[i] = b.swap(0, Ordering::Relaxed);
        }
        let total: u64 = counts.iter().sum();
        self.total.store(0, Ordering::Relaxed);
        HistogramSnapshot {
            total,
            p50_us: percentile(&counts, total, 0.50),
            p95_us: percentile(&counts, total, 0.95),
            max_bucket_us: if total > 0 { top_edge(&counts) } else { 0 },
            buckets: counts.to_vec(),
        }
    }
}

/// Map a µs value to its bucket index.
fn bucket_index(value_us: u64) -> usize {
    if value_us == 0 {
        return 0;
    }
    let scaled = value_us / SCALE;
    // floor(log2(scaled)) + 1; scaled >= 1 always here.
    let idx = 64 - scaled.leading_zeros() as usize;
    idx.min(BUCKETS - 1)
}

/// Upper edge (µs) of the highest non-empty bucket, or 0 when empty.
fn top_edge(counts: &[u64; BUCKETS]) -> u64 {
    for i in (1..BUCKETS).rev() {
        if counts[i] > 0 {
            return SCALE.saturating_mul(1u64 << i).saturating_sub(1);
        }
    }
    0
}

/// Linear-interpolated percentile from bucket counts. `p` in [0,1].
fn percentile(counts: &[u64; BUCKETS], total: u64, p: f64) -> u64 {
    if total == 0 {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let target = (total as f64 * p).ceil() as u64;
    let mut cum = 0u64;
    for (i, c) in counts.iter().enumerate() {
        cum += c;
        if cum >= target {
            // Bucket i holds values in [SCALE·2^(i-1), SCALE·2^i); report its
            // lower edge as the estimate (bucket 0: sub-SCALE values).
            if i == 0 {
                return SCALE / 2;
            }
            return SCALE.saturating_mul(1u64 << (i - 1));
        }
    }
    top_edge(counts)
}

/// Drained histogram statistics for one window.
#[derive(Clone, Debug, Serialize)]
pub struct HistogramSnapshot {
    /// Total samples in the window.
    pub total: u64,
    /// Estimated 50th percentile (µs).
    pub p50_us: u64,
    /// Estimated 95th percentile (µs).
    pub p95_us: u64,
    /// Upper edge of the highest observed bucket (µs), 0 when empty.
    pub max_bucket_us: u64,
    /// Raw per-bucket counts (for offline analysis / trace joins).
    pub buckets: Vec<u64>,
}

/// Per-frame metrics collected by the encoder loop.
///
/// All timing values are in microseconds so they can be represented as
/// integers without precision loss.  Cumulative counters (`frames_encoded`,
/// `dropped_frames`) are reset to zero when the encoder restarts.
#[derive(Clone, Default, Serialize, Debug)]
pub struct EncoderMetrics {
    /// Unix timestamp in milliseconds when this snapshot was taken.
    pub timestamp_ms: u64,
    /// Cumulative number of frames successfully encoded since startup.
    pub frames_encoded: u64,
    /// Time taken by the last `encoder.encode()` call, in microseconds.
    pub encode_time_us: u64,
    /// Time between compositor frame capture and encoder receipt, in microseconds.
    /// Elevated values indicate GPU fence stalls or compositor backpressure.
    pub capture_latency_us: u64,
    /// Compressed size of the last encoded frame in bytes.
    pub frame_size_bytes: usize,
    /// Whether the last encoded frame was a keyframe (IDR).
    pub keyframe: bool,
    /// Cumulative number of frames dropped due to broadcast channel lag.
    pub dropped_frames: u64,
    /// Current encoder width in pixels.
    pub width: u32,
    /// Current encoder height in pixels.
    pub height: u32,
    /// Median encode time over the last drained window (µs), 0 when empty.
    pub encode_p50_us: u64,
    /// Median capture→encode-start latency over the last drained window (µs).
    pub capture_p50_us: u64,
    /// 95th percentile capture→encode-start latency over the last window (µs).
    pub capture_p95_us: u64,
    /// Distribution of encode times over the emission window (µs). Shared
    /// across clones via `Arc`; skipped in JSON (drain with `snapshot()`).
    /// `None` when the metrics producer has not allocated histograms.
    #[serde(skip)]
    pub encode_hist: Option<Arc<LatencyHistogram>>,
    /// Distribution of capture→encode-start latency over the window (µs).
    #[serde(skip)]
    pub capture_hist: Option<Arc<LatencyHistogram>>,
}

/// System-level metrics sampled by a background task every second.
#[derive(Clone, Default, Serialize, Debug)]
pub struct SystemMetrics {
    /// All-core average CPU utilization, 0–100.  `None` if unavailable.
    pub cpu_usage_pct: Option<f32>,
    /// RSS memory currently in use by the process, in mebibytes.  `None` if unavailable.
    pub mem_used_mb: Option<u32>,
    /// Total system memory in mebibytes.  `None` if unavailable.
    pub mem_total_mb: Option<u32>,
}

/// Combined snapshot sent to the browser as a single `metrics` WebSocket message.
#[derive(Clone, Default, Serialize, Debug)]
pub struct ServerMetrics {
    pub encoder: EncoderMetrics,
    pub system: SystemMetrics,
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn server_metrics_serde_round_trips() {
        let m = ServerMetrics {
            encoder: EncoderMetrics {
                encode_p50_us: 150,
                capture_p50_us: 400,
                capture_p95_us: 900,
                ..Default::default()
            },
            system: SystemMetrics {
                cpu_usage_pct: Some(42.5),
                mem_used_mb: Some(1024),
                mem_total_mb: Some(16384),
            },
        };
        let json = serde_json::to_string(&m).unwrap();
        // ServerMetrics is serialize-only (pushed to the browser).
        assert!(json.contains("encoder"));
        assert!(json.contains("system"));
        assert!(json.contains("42.5"));
        assert!(json.contains("\"encode_p50_us\":150"));
        assert!(json.contains("\"capture_p95_us\":900"));
    }

    #[test]
    fn system_metrics_defaults_to_none() {
        let s = SystemMetrics::default();
        assert!(s.cpu_usage_pct.is_none());
        assert!(s.mem_used_mb.is_none());
        assert!(s.mem_total_mb.is_none());
    }

    #[test]
    fn histogram_bucket_edges() {
        // Bucket 0: values below SCALE (100 µs).
        assert_eq!(bucket_index(0), 0);
        assert_eq!(bucket_index(50), 0);
        // Bucket 1: [100, 200) µs.
        assert_eq!(bucket_index(100), 1);
        assert_eq!(bucket_index(199), 1);
        // Bucket 2: [200, 400) µs.
        assert_eq!(bucket_index(200), 2);
        assert_eq!(bucket_index(399), 2);
        // Large values clamp into the top bucket rather than panicking.
        assert_eq!(bucket_index(u64::MAX), BUCKETS - 1);
    }

    #[test]
    fn histogram_percentiles_and_drain() {
        let h = LatencyHistogram::default();
        assert_eq!(h.count(), 0);
        let snap = h.snapshot();
        assert_eq!(snap.total, 0);
        assert_eq!(snap.p50_us, 0);
        assert_eq!(snap.max_bucket_us, 0);

        // 10 samples in bucket 1 (100–199 µs), 1 in bucket 2 (200–399 µs).
        for _ in 0..10 {
            h.record(150);
        }
        h.record(300);
        assert_eq!(h.count(), 11);
        let snap = h.snapshot();
        assert_eq!(snap.total, 11);
        // p50 (6th of 11) lands in bucket 1 → lower edge 100 µs; p95 (11th)
        // is the single bucket-2 sample → its lower edge 200 µs.
        assert_eq!(snap.p50_us, 100);
        assert_eq!(snap.p95_us, 200);
        // Highest non-empty bucket is 2 → upper edge 399 µs.
        assert_eq!(snap.max_bucket_us, 399);
        // Draining resets the window.
        assert_eq!(h.count(), 0);
        let snap2 = h.snapshot();
        assert_eq!(snap2.total, 0);
    }

    #[test]
    fn histogram_snapshot_buckets_sum_to_total() {
        let h = LatencyHistogram::default();
        for v in [1u64, 99, 100, 999, 1_000, 1_000_000, u64::MAX] {
            h.record(v);
        }
        let snap = h.snapshot();
        assert_eq!(snap.total, 7);
        assert_eq!(snap.buckets.iter().sum::<u64>(), 7);
    }

    #[test]
    fn encoder_metrics_serde_skips_histograms() {
        let m = EncoderMetrics {
            timestamp_ms: 1,
            frames_encoded: 2,
            encode_time_us: 3,
            capture_latency_us: 4,
            frame_size_bytes: 5,
            keyframe: true,
            dropped_frames: 0,
            width: 64,
            height: 64,
            encode_p50_us: 100,
            capture_p50_us: 200,
            capture_p95_us: 300,
            encode_hist: Some(Arc::new(LatencyHistogram::default())),
            capture_hist: None,
        };
        let json = serde_json::to_string(&m).unwrap();
        assert!(!json.contains("encode_hist"));
        assert!(!json.contains("capture_hist"));
        assert!(json.contains("\"frames_encoded\":2"));
    }
}
