//! [`InputEvent`] JSON serialization matching the lumen browser client.
//!
//! The wire schema is defined by `lumen-compositor::InputEvent`
//! (`#[serde(tag = "type", rename_all = "snake_case")]`).  This module mirrors
//! it as plain serde structs so the e2e crate does not need to depend on the
//! compositor crate (which pulls in Smithay).

use serde_json::{json, Value};

/// Keyboard key press/release event.
///
/// `scancode` is a Linux evdev scancode; the compositor adds +8 for XKB.
#[derive(Debug, Clone, Copy)]
pub struct KeyboardKey {
    /// Linux evdev scancode (see `web/lumen-client.mjs` KEY_MAP).
    pub scancode: u32,
    /// 1 = pressed, 0 = released.
    pub state: u32,
}

/// Absolute pointer motion in compositor logical pixels.
#[derive(Debug, Clone, Copy)]
pub struct PointerMotion {
    /// X coordinate in logical pixels.
    pub x: f64,
    /// Y coordinate in logical pixels.
    pub y: f64,
}

/// Relative pointer motion (pointer-lock mode).
#[derive(Debug, Clone, Copy)]
pub struct PointerMotionRelative {
    /// Horizontal delta in logical pixels.
    pub dx: f64,
    /// Vertical delta in logical pixels.
    pub dy: f64,
}

/// Pointer button press/release. `btn` uses Linux evdev BTN_* codes
/// (BTN_LEFT = 272, BTN_RIGHT = 273, BTN_MIDDLE = 274).
#[derive(Debug, Clone, Copy)]
pub struct PointerButton {
    /// Linux evdev button code.
    pub btn: u32,
    /// 1 = pressed, 0 = released.
    pub state: u32,
}

/// Scroll axis event. `source` is `"wheel"` or `"continuous"`.
#[derive(Debug, Clone, Copy)]
pub struct PointerAxis {
    /// Horizontal scroll delta in pixels.
    pub x: f64,
    /// Vertical scroll delta in pixels.
    pub y: f64,
}

/// Any event sendable on the `input` data channel.
#[derive(Debug, Clone, Copy)]
pub enum Event {
    /// Keyboard key press or release.
    Keyboard(KeyboardKey),
    /// Absolute pointer motion.
    Motion(PointerMotion),
    /// Relative pointer motion (pointer lock).
    MotionRelative(PointerMotionRelative),
    /// Pointer button press or release.
    Button(PointerButton),
    /// Scroll axis event.
    Axis(PointerAxis),
}

impl Event {
    /// Short discriminant name for logging/debugging.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Keyboard(_) => "keyboard_key",
            Self::Motion(_) => "pointer_motion",
            Self::MotionRelative(_) => "pointer_motion_relative",
            Self::Button(_) => "pointer_button",
            Self::Axis(_) => "pointer_axis",
        }
    }

    /// Serialize to the JSON object expected by the lumen data channel.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Keyboard(k) => json!({
                "type": "keyboard_key",
                "scancode": k.scancode,
                "state": k.state,
            }),
            Self::Motion(m) => json!({
                "type": "pointer_motion",
                "x": m.x,
                "y": m.y,
            }),
            Self::MotionRelative(m) => json!({
                "type": "pointer_motion_relative",
                "dx": m.dx,
                "dy": m.dy,
            }),
            Self::Button(b) => json!({
                "type": "pointer_button",
                "btn": b.btn,
                "state": b.state,
            }),
            Self::Axis(a) => json!({
                "type": "pointer_axis",
                "x": a.x,
                "y": a.y,
                "source": "wheel",
            }),
        }
    }
}

/// Convenience: press then release a key with the given evdev scancode.
#[must_use]
pub fn tap_key(scancode: u32) -> [Event; 2] {
    [
        Event::Keyboard(KeyboardKey { scancode, state: 1 }),
        Event::Keyboard(KeyboardKey { scancode, state: 0 }),
    ]
}

/// Convenience: press then release a pointer button (BTN_LEFT = 272 etc.).
#[must_use]
pub fn click_button(btn: u32) -> [Event; 2] {
    [
        Event::Button(PointerButton { btn, state: 1 }),
        Event::Button(PointerButton { btn, state: 0 }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_json_matches_server_schema() {
        let v = Event::Keyboard(KeyboardKey {
            scancode: 30,
            state: 1,
        })
        .to_json();
        assert_eq!(v["type"], "keyboard_key");
        assert_eq!(v["scancode"], 30);
        assert_eq!(v["state"], 1);
    }

    #[test]
    fn motion_and_button_json() {
        let v = Event::Motion(PointerMotion { x: 1.5, y: 2.5 }).to_json();
        assert_eq!(v["type"], "pointer_motion");
        assert_eq!(v["x"], 1.5);
        let v = Event::Button(PointerButton { btn: 272, state: 0 }).to_json();
        assert_eq!(v["type"], "pointer_button");
        assert_eq!(v["btn"], 272);
    }

    #[test]
    fn tap_and_click_pairs() {
        let taps = tap_key(41);
        assert_eq!(taps[0].to_json()["state"], 1);
        assert_eq!(taps[1].to_json()["state"], 0);
        let clicks = click_button(273);
        assert_eq!(clicks[0].to_json()["btn"], 273);
    }
}
