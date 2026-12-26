//! Shared input-event tracking for transports that receive JSON input events
//! from the browser.
//!
//! Both the WebRTC data channel and the WebSocket media socket parse the same
//! [`InputEvent`] JSON schema, so parsing plus pressed-key bookkeeping lives
//! here once instead of being duplicated per transport. The pressed-key set
//! exists so a session can synthesize key-release events for keys still held
//! when the peer disconnects abruptly (see [`InputTracker::take_pressed_keys`]).

use std::collections::HashSet;

use lumen_compositor::InputEvent;
use tokio::sync::Mutex;

/// Parses browser input JSON and tracks pressed keys.
///
/// One instance per session; both transports call
/// [`push_json`](Self::push_json) with the raw message text and drain the
/// queue via [`drain_events`](Self::drain_events).
#[derive(Default)]
pub struct InputTracker {
    events: Mutex<Vec<InputEvent>>,
    pressed_keys: Mutex<HashSet<u32>>,
}

impl InputTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse one raw browser message and queue it. Keyboard events update the
    /// pressed-key set so releases can be synthesized on disconnect. Unparseable
    /// messages are logged and dropped.
    pub async fn push_json(&self, json: &str) {
        let ev: InputEvent = match serde_json::from_str(json) {
            Ok(ev) => ev,
            Err(e) => {
                tracing::warn!("Input parse error: {e}");
                return;
            }
        };
        if let InputEvent::KeyboardKey { scancode, state } = &ev {
            let mut keys = self.pressed_keys.lock().await;
            if *state == 1 {
                keys.insert(*scancode);
            } else {
                keys.remove(scancode);
            }
        }
        self.events.lock().await.push(ev);
    }

    /// Drain queued input events for forwarding to the compositor.
    pub async fn drain_events(&self) -> Vec<InputEvent> {
        std::mem::take(&mut *self.events.lock().await)
    }

    /// Synthetic key-release events for keys still held down, clearing the set.
    /// Call when a session ends so stuck keys are released at the compositor.
    pub async fn take_pressed_keys(&self) -> Vec<InputEvent> {
        std::mem::take(&mut *self.pressed_keys.lock().await)
            .into_iter()
            .map(|scancode| InputEvent::KeyboardKey { scancode, state: 0 })
            .collect()
    }
}

#[cfg(test)]
// Test code may panic freely — a failed assertion should be loud.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn parses_and_queues_events() {
        let t = InputTracker::new();
        t.push_json(r#"{"type":"keyboard_key","scancode":30,"state":1}"#)
            .await;
        t.push_json(r#"{"type":"pointer_motion_relative","dx":2,"dy":-1}"#)
            .await;
        assert_eq!(t.drain_events().await.len(), 2);
    }

    #[tokio::test]
    async fn unparseable_input_is_dropped() {
        let t = InputTracker::new();
        t.push_json("not json").await;
        assert!(t.drain_events().await.is_empty());
    }

    #[tokio::test]
    async fn pressed_keys_track_press_release() {
        let t = InputTracker::new();
        t.push_json(r#"{"type":"keyboard_key","scancode":30,"state":1}"#)
            .await;
        t.push_json(r#"{"type":"keyboard_key","scancode":9,"state":1}"#)
            .await;
        t.push_json(r#"{"type":"keyboard_key","scancode":30,"state":0}"#)
            .await;
        let releases = t.take_pressed_keys().await;
        assert_eq!(releases.len(), 1);
        match &releases[0] {
            InputEvent::KeyboardKey { scancode, state } => {
                assert_eq!(*scancode, 9);
                assert_eq!(*state, 0);
            }
            other => panic!("expected keyboard release, got {other:?}"),
        }
        // Second call is empty (keys cleared).
        assert!(t.take_pressed_keys().await.is_empty());
    }
}
