//! Server-side collector for browser performance samples.
//!
//! When a profiling session is active (`LUMEN_PROFILE=1`), the browser posts
//! `getStats()` snapshots to `/api/profile/stats`. Each sample is appended to
//! one JSONL file alongside the compositor's own frame trace, so server- and
//! client-side numbers can be correlated by wall-clock time without a second
//! tool. Samples are also counted in-memory for quick inspection.

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum accepted sample size (bytes). Guards against a misbehaving client
/// filling the disk; one `getStats()` snapshot is ~2–4 KB.
const MAX_SAMPLE_BYTES: usize = 16 * 1024;

fn profile_dir() -> std::path::PathBuf {
    std::env::var("LUMEN_PROFILE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/tmp/lumen-profile"))
}

/// Process-wide collector. Inert (no file I/O) unless `LUMEN_PROFILE=1`.
pub struct ProfileCollector {
    enabled: bool,
    file: Mutex<Option<std::fs::File>>,
    samples: AtomicU64,
}

impl ProfileCollector {
    fn new() -> Self {
        let enabled = std::env::var("LUMEN_PROFILE").is_ok_and(|v| v == "1");
        Self {
            enabled,
            file: Mutex::new(None),
            samples: AtomicU64::new(0),
        }
    }

    /// Ensure the JSONL file is open, returning true when writes are possible.
    fn ensure_file(&self) -> bool {
        if !self.enabled {
            return false;
        }
        let mut guard = self
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none() {
            std::fs::create_dir_all(profile_dir()).ok();
            let path = profile_dir().join(format!("browser-{}.jsonl", std::process::id()));
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                Ok(f) => *guard = Some(f),
                Err(e) => {
                    tracing::warn!("Profile collector: cannot open {}: {e}", path.display());
                    return false;
                }
            }
        }
        true
    }

    /// Record one browser stats sample. `sample` is the raw JSON body posted
    /// by the client; it is prefixed with a server-side wall-clock timestamp
    /// so both sides can be joined on time. Returns false when tracing is off
    /// or the payload was rejected.
    pub fn record(&self, sample: &str) -> bool {
        if !self.enabled || sample.len() > MAX_SAMPLE_BYTES {
            return false;
        }
        let wall_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0),
        )
        .unwrap_or(u64::MAX);
        self.samples.fetch_add(1, Ordering::Relaxed);
        // Escape the payload as a JSON string field so the line stays valid
        // JSONL even if the client sends something unexpected.
        if !self.ensure_file() {
            return true;
        }
        let escaped =
            serde_json::to_string(sample).unwrap_or_else(|_| "\"<unencodable>\"".to_string());
        let mut guard = self
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(file) = guard.as_mut() {
            let _ = writeln!(file, "{{\"wall_ms\":{wall_ms},\"sample\":{}}}", escaped);
            let _ = file.flush();
        }
        true
    }

    /// True when tracing is active (`LUMEN_PROFILE=1`).
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Number of samples recorded so far.
    pub fn samples(&self) -> u64 {
        self.samples.load(Ordering::Relaxed)
    }
}

static COLLECTOR: OnceLock<ProfileCollector> = OnceLock::new();

/// Process-wide collector handle.
pub fn collector() -> &'static ProfileCollector {
    COLLECTOR.get_or_init(ProfileCollector::new)
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// `LUMEN_PROFILE` is read from the process environment at collector
    /// construction, and `std::env` mutation is process-global (not
    /// thread-safe). Tests that toggle it must run one at a time or they race:
    /// one test's `set_var("1")` can be observed by another test that expects
    /// the var unset. This lock serializes every env-touching test here.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn disabled_collector_rejects() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::env::remove_var("LUMEN_PROFILE");
        let c = ProfileCollector::new();
        assert!(!c.enabled());
        assert!(!c.record(r#"{"fps":30}"#));
        assert_eq!(c.samples(), 0);
    }

    #[test]
    fn oversized_payload_rejected() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::env::set_var("LUMEN_PROFILE", "1");
        let c = ProfileCollector::new();
        let big = "x".repeat(MAX_SAMPLE_BYTES + 1);
        assert!(!c.record(&big));
        assert_eq!(c.samples(), 0);
    }

    #[test]
    fn sample_counter_increments() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::env::set_var("LUMEN_PROFILE", "1");
        let c = ProfileCollector::new();
        // File I/O may fail in a sandbox; the counter still tracks intent.
        let _ = c.record(r#"{"t":1}"#);
        assert_eq!(c.samples(), 1);
    }
}
