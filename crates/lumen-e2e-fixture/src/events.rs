//! Append-only JSONL back channel for e2e tests.
//!
//! Every input event the fixture receives is written as one JSON line to the
//! configured path. Tests read the file via `podman exec cat` and assert on
//! the events without needing pixel decoding.

use std::fs::{OpenOptions, File};
use std::io::{Write, Result as IoResult};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Serialized event record written to the JSONL file.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct EventRecord {
    /// Unix millis since epoch when the fixture received the event.
    pub ts_ms: u64,
    /// Event kind: "key", "motion", "button", "enter", "leave".
    pub kind: &'static str,
    /// For keys: evdev-style key code from wl_keyboard.key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<u32>,
    /// For keys/buttons: true = pressed, false = released.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pressed: Option<bool>,
    /// Surface-local X coordinate (motion/enter).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    /// Surface-local Y coordinate (motion/enter).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    /// Mouse button code (button events).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub button: Option<u32>,
}

/// Append-only writer for the event log.
pub struct EventLog {
    file: File,
}

impl EventLog {
    /// Open (creating if needed) the event log at `path`, truncating any
    /// previous contents so each test run starts fresh.
    pub fn create(path: &Path) -> IoResult<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        Ok(Self { file })
    }

    /// Append one event record. Errors are silently ignored — the back
    /// channel must never crash the fixture.
    pub fn log(&mut self, rec: &EventRecord) {
        let Ok(json) = serde_json::to_string(rec) else {
            return;
        };
        let _ = writeln!(self.file, "{json}");
        let _ = self.file.flush();
    }

}

/// Current Unix time in milliseconds.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

impl EventRecord {
    /// Key event record.
    #[must_use]
    pub fn key(key: u32, pressed: bool) -> Self {
        Self {
            ts_ms: now_ms(),
            kind: "key",
            key: Some(key),
            pressed: Some(pressed),
            x: None,
            y: None,
            button: None,
        }
    }

    /// Pointer motion record.
    #[must_use]
    pub fn motion(x: f64, y: f64) -> Self {
        Self {
            ts_ms: now_ms(),
            kind: "motion",
            key: None,
            pressed: None,
            x: Some(x),
            y: Some(y),
            button: None,
        }
    }

    /// Pointer button record.
    #[must_use]
    pub fn button(button: u32, pressed: bool) -> Self {
        Self {
            ts_ms: now_ms(),
            kind: "button",
            key: None,
            pressed: Some(pressed),
            x: None,
            y: None,
            button: Some(button),
        }
    }

    /// Pointer enter record.
    #[must_use]
    pub fn enter(x: f64, y: f64) -> Self {
        Self {
            ts_ms: now_ms(),
            kind: "enter",
            key: None,
            pressed: None,
            x: Some(x),
            y: Some(y),
            button: None,
        }
    }

    /// Pointer leave record.
    #[must_use]
    pub fn leave() -> Self {
        Self {
            ts_ms: now_ms(),
            kind: "leave",
            key: None,
            pressed: None,
            x: None,
            y: None,
            button: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_records_serialize() {
        let rec = EventRecord::key(45, true);
        let json = serde_json::to_string(&rec).unwrap();
        assert!(json.contains("\"kind\":\"key\""));
        assert!(json.contains("\"key\":45"));
        assert!(json.contains("\"pressed\":true"));

        let rec2 = EventRecord::motion(100.5, 200.25);
        let json2 = serde_json::to_string(&rec2).unwrap();
        assert!(json2.contains("\"kind\":\"motion\""));
        assert!(json2.contains("\"x\":100.5"));
    }

    #[test]
    fn log_writes_jsonl() {
        let dir = std::env::temp_dir().join("lumen-fixture-test-log");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("events.jsonl");

        {
            let mut log = EventLog::create(&path).unwrap();
            log.log(&EventRecord::key(35, true));
            log.log(&EventRecord::button(272, false));
        }

        let contents = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"key\":35"));
        assert!(lines[1].contains("\"button\":272"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}