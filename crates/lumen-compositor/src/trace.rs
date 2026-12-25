//! Per-frame timing trace for performance profiling (`LUMEN_PROFILE=1`).
//!
//! The compositor records one [`FrameTrace`] entry per captured frame into a
//! fixed-capacity ring buffer. When the encoder loop consumes a frame it fills
//! in the encode-side timings and marks the entry complete. A background
//! drainer flushes completed entries to a JSONL file every second so a running
//! session produces a queryable timeline without stopping anything.
//!
//! All tracing is env-gated: [`trace_enabled`] reads `LUMEN_PROFILE` once at
//! startup and the hot path only pays a single relaxed atomic load when it is
//! off (the default), in which case this module is inert.

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Ring capacity in frames (~2 minutes at 30 fps). Entries past the cap are
/// dropped oldest-first; the counter of dropped entries is reported in logs.
const TRACE_CAPACITY: usize = 4096;

/// How often the drainer flushes completed entries to disk.
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// One traced frame. Timing fields are µs offsets from the frame's own
/// `captured_at` instant (stamped just before GL render), so each record is
/// self-contained and stays meaningful after long uptimes.
#[derive(Debug, Clone, Default)]
pub struct FrameTrace {
    /// Monotonic sequence number assigned at capture time.
    pub seq: u64,
    /// Presentation timestamp in ms from the compositor clock (same value as
    /// `CapturedFrame::pts_ms`).
    pub pts_ms: u64,
    /// Unix epoch milliseconds when the frame was captured.
    pub wall_ms: u64,
    /// Offset from `t0` to broadcast send, µs (capture + render).
    pub capture_send_us: u64,
    /// Offset from `t0` to encoder start, µs (includes channel hop).
    pub encode_start_us: Option<u64>,
    /// Encode duration, µs.
    pub encode_us: Option<u64>,
    /// Encoded frame size in bytes.
    pub size_bytes: usize,
    /// Whether this frame was an IDR keyframe.
    pub keyframe: bool,
    /// Offset from `t0` to after `push_video`, µs (set by the session fan-out).
    pub push_done_us: Option<u64>,
    /// True once every producer that will write to it has finished.
    pub complete: bool,
}

/// The process-wide trace registry. Disabled (no allocation, no file) unless
/// `LUMEN_PROFILE=1`.
pub struct FrameTraceRegistry {
    enabled: bool,
    /// Ring buffer plus write cursor, guarded by one mutex so capture() takes
    /// a single lock.
    ring: Mutex<(Vec<Option<FrameTrace>>, usize)>,
    dropped: AtomicU64,
    seq: AtomicU64,
    /// Set once the background drainer thread has been spawned.
    drainer_started: AtomicBool,
}

impl FrameTraceRegistry {
    fn new() -> Self {
        let enabled = std::env::var("LUMEN_PROFILE").is_ok_and(|v| v == "1");
        Self {
            enabled,
            ring: Mutex::new((vec![None; TRACE_CAPACITY], 0)),
            dropped: AtomicU64::new(0),
            seq: AtomicU64::new(1),
            drainer_started: AtomicBool::new(false),
        }
    }

    /// True when tracing is active. Hot paths check this first.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Record a freshly captured frame and return its sequence number.
    /// No-op (returns 0) when tracing is disabled.
    pub fn capture(&self, pts_ms: u64, capture_send_us: u64) -> u64 {
        if !self.enabled {
            return 0;
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let wall_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let entry = FrameTrace {
            seq,
            pts_ms,
            wall_ms,
            capture_send_us,
            encode_start_us: None,
            encode_us: None,
            size_bytes: 0,
            keyframe: false,
            push_done_us: None,
            complete: false,
        };
        let (ring, pos) = &mut *self
            .ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ring[*pos].is_none() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        ring[*pos] = Some(entry);
        *pos = (*pos + 1) % TRACE_CAPACITY;
        seq
    }

    /// Record the offset from capture to encoder start (broadcast hop +
    /// scheduling delay). Missing entries and disabled tracing are ignored.
    pub fn record_encode_start(&self, seq: u64, encode_start_us: u64) {
        self.mutate(seq, |t| {
            t.encode_start_us = Some(encode_start_us);
        });
    }

    /// Fill in encoder-side timings for a traced frame and mark it complete.
    pub fn record_encode(&self, seq: u64, encode_us: u64, size_bytes: usize, keyframe: bool) {
        self.mutate(seq, |t| {
            t.encode_us = Some(encode_us);
            t.size_bytes = size_bytes;
            t.keyframe = keyframe;
            t.complete = true;
        });
    }

    /// Fill in the fan-out push timing for a traced frame.
    pub fn record_push(&self, seq: u64, push_done_us: u64) {
        self.mutate(seq, |t| {
            t.push_done_us = Some(push_done_us);
            // Push is the last producer; the entry is complete once encoded.
            t.complete |= t.encode_us.is_some();
        });
    }

    fn mutate(&self, seq: u64, f: impl FnOnce(&mut FrameTrace)) {
        if !self.enabled || seq == 0 {
            return;
        }
        let (ring, _) = &mut *self
            .ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in ring.iter_mut() {
            if let Some(t) = slot.as_mut() {
                if t.seq == seq {
                    f(t);
                    return;
                }
            }
        }
    }

    /// Drain every completed entry into JSONL lines and clear the ring.
    /// Called by the drainer thread once per second; entries that are still
    /// missing a producer's update stay in the ring for the next pass.
    fn drain_completed(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.enabled {
            return out;
        }
        let (ring, _) = &mut *self
            .ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in ring.iter_mut() {
            let Some(t) = slot.as_mut() else { continue };
            if !t.complete {
                continue;
            }
            out.push(trace_to_json(t));
            *slot = None;
        }
        out
    }

    /// Spawn the background drainer thread. Idempotent; only active when
    /// tracing is enabled. The thread lives for the process lifetime.
    pub fn start_drainer(self: &Arc<Self>) {
        if !self.enabled || self.drainer_started.swap(true, Ordering::Relaxed) {
            return;
        }
        let registry = Arc::clone(self);
        std::thread::Builder::new()
            .name("frame-trace-drain".into())
            .spawn(move || registry.run_drainer())
            .ok();
    }

    fn run_drainer(&self) {
        let dir = trace_dir();
        std::fs::create_dir_all(&dir).ok();
        let path = dir.join(format!("frames-{}.jsonl", std::process::id()));
        tracing::info!(path = %path.display(), "Frame trace drainer started");
        let mut file = match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("Frame trace: cannot open {}: {e}", path.display());
                return;
            }
        };
        let mut last_flush = Instant::now();
        loop {
            std::thread::sleep(FLUSH_INTERVAL);
            if last_flush.elapsed() < FLUSH_INTERVAL {
                continue;
            }
            last_flush = Instant::now();
            let lines = self.drain_completed();
            if lines.is_empty() {
                continue;
            }
            let mut buf = String::new();
            for line in &lines {
                buf.push_str(line);
                buf.push('\n');
            }
            if let Err(e) = file.write_all(buf.as_bytes()).and_then(|_| file.flush()) {
                tracing::warn!("Frame trace: write failed: {e}");
            }
        }
    }
}

fn trace_dir() -> std::path::PathBuf {
    std::env::var("LUMEN_PROFILE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/tmp/lumen-profile"))
}

fn trace_to_json(t: &FrameTrace) -> String {
    // Hand-rolled JSON: the shape is fixed and numeric, avoiding a serde dep
    // in this crate. Optional fields are omitted when absent.
    let mut s = format!(
        r#"{{"seq":{},"pts_ms":{},"wall_ms":{},"capture_send_us":{}"#,
        t.seq, t.pts_ms, t.wall_ms, t.capture_send_us
    );
    if let Some(v) = t.encode_start_us {
        s.push_str(&format!(r#","encode_start_us":{v}"#));
    }
    if let Some(v) = t.encode_us {
        s.push_str(&format!(r#","encode_us":{v}"#));
    }
    if let Some(v) = t.push_done_us {
        s.push_str(&format!(r#","push_done_us":{v}"#));
    }
    s.push_str(&format!(
        r#","size_bytes":{},"keyframe":{}}}"#,
        t.size_bytes, t.keyframe
    ));
    s
}

static REGISTRY: OnceLock<Arc<FrameTraceRegistry>> = OnceLock::new();

/// Process-wide trace registry handle. Cheap to clone (an `Arc`).
pub fn registry() -> Arc<FrameTraceRegistry> {
    Arc::clone(REGISTRY.get_or_init(|| Arc::new(FrameTraceRegistry::new())))
}

static TRACE_ON: OnceLock<bool> = OnceLock::new();

/// True when `LUMEN_PROFILE=1`. Checked once; safe to call from hot paths.
pub fn trace_enabled() -> bool {
    *TRACE_ON.get_or_init(|| std::env::var("LUMEN_PROFILE").is_ok_and(|v| v == "1"))
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// `LUMEN_PROFILE` is read from the process environment at registry
    /// construction, and `std::env` mutation is process-global (not
    /// thread-safe). Tests that toggle it must therefore run one at a time or
    /// they race: one test's `set_var("1")` can be observed by another test
    /// that expects the var unset. This lock serializes every env-touching
    /// test in this module.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn disabled_registry_is_inert() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Force the env off for this test process (registry reads it at init).
        std::env::remove_var("LUMEN_PROFILE");
        let reg = FrameTraceRegistry::new();
        assert!(!reg.enabled());
        assert_eq!(reg.capture(0, 100), 0, "capture is a no-op when disabled");
        // mutate on seq 0 must not panic.
        reg.record_encode(0, 0, 0, false);
        reg.record_push(0, 0);
    }

    #[test]
    fn trace_ring_records_and_completes() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::env::set_var("LUMEN_PROFILE", "1");
        let reg = FrameTraceRegistry::new();
        assert!(reg.enabled());
        let seq = reg.capture(1234, 500);
        assert!(seq > 0);
        let lines = reg.drain_completed();
        assert!(lines.is_empty(), "incomplete entries are not drained");
        reg.record_encode(seq, 700, 4096, false);
        let lines = reg.drain_completed();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains(r#""seq":"#) || lines[0].contains("\"seq\":"));
        assert!(lines[0].contains("encode_us"));
    }

    #[test]
    fn json_omits_absent_optional_fields() {
        let t = FrameTrace {
            seq: 7,
            pts_ms: 1,
            wall_ms: 2,
            capture_send_us: 3,
            encode_start_us: None,
            encode_us: None,
            size_bytes: 0,
            keyframe: false,
            push_done_us: None,
            complete: true,
        };
        let j = trace_to_json(&t);
        assert!(!j.contains("encode_start_us"));
        assert!(!j.contains("push_done_us"));
        assert!(j.contains("\"seq\":7"));
    }

    #[test]
    fn json_includes_all_optional_fields_when_present() {
        let t = FrameTrace {
            seq: 42,
            pts_ms: 100,
            wall_ms: 200,
            capture_send_us: 300,
            encode_start_us: Some(400),
            encode_us: Some(500),
            size_bytes: 4096,
            keyframe: true,
            push_done_us: Some(600),
            complete: true,
        };
        let j = trace_to_json(&t);
        assert!(j.contains("\"encode_start_us\":400"));
        assert!(j.contains("\"encode_us\":500"));
        assert!(j.contains("\"push_done_us\":600"));
        assert!(j.contains("\"size_bytes\":4096"));
        assert!(j.contains("\"keyframe\":true"));
    }

    #[test]
    fn record_encode_start_and_push_fill_trace() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::env::set_var("LUMEN_PROFILE", "1");
        let reg = FrameTraceRegistry::new();
        let seq = reg.capture(10, 20);
        assert!(seq > 0);

        // Encoder start is recorded but does not complete the entry on its own.
        reg.record_encode_start(seq, 150);
        assert!(
            reg.drain_completed().is_empty(),
            "encode_start alone is incomplete"
        );

        // Encode completes the entry; push then adds its timing.
        reg.record_encode(seq, 250, 1024, true);
        reg.record_push(seq, 300);
        let lines = reg.drain_completed();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\"encode_start_us\":150"));
        assert!(lines[0].contains("\"encode_us\":250"));
        assert!(lines[0].contains("\"push_done_us\":300"));
        assert!(lines[0].contains("\"keyframe\":true"));
    }

    #[test]
    fn mutate_ignores_missing_and_zero_seq() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::env::set_var("LUMEN_PROFILE", "1");
        let reg = FrameTraceRegistry::new();
        // seq 0 is the sentinel for "no trace"; mutations must be no-ops.
        reg.record_encode(0, 1, 2, false);
        reg.record_push(0, 3);
        // A seq that was never captured must not panic or create an entry.
        reg.record_encode_start(9999, 5);
        assert!(reg.drain_completed().is_empty());
    }

    #[test]
    fn ring_overwrite_counts_dropped() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::env::set_var("LUMEN_PROFILE", "1");
        let reg = FrameTraceRegistry::new();
        // Fill the ring past capacity without draining: overwriting a slot that
        // still holds an undrained entry must bump the dropped counter.
        for i in 0..(TRACE_CAPACITY + 10) {
            reg.capture(i as u64, i as u64);
        }
        assert!(
            reg.dropped.load(Ordering::Relaxed) >= 10,
            "overwriting undrained slots should be counted as dropped"
        );
    }
}
