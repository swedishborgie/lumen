//! Virtual gamepad device management for the Lumen compositor.
//!
//! Creates up to [`MAX_GAMEPADS`] virtual Linux input devices via `uinput` — one
//! per browser-connected gamepad.  Applications (SDL2, libinput, raw evdev) see
//! these as ordinary `/dev/input/eventXXX` devices without any LD_PRELOAD magic.
//!
//! # Prerequisites
//!
//! The process must have write access to `/dev/uinput`.  On most systems this
//! requires membership of the `input` group or a udev rule such as:
//!
//! ```text
//! KERNEL=="uinput", MODE="0660", GROUP="input"
//! ```
//!
//! If `/dev/uinput` is inaccessible, [`GamepadManager::new`] returns
//! `Err(GamepadError::UinputOpen)` and the caller should log a warning and
//! continue without gamepad support.

mod device;

use std::collections::HashMap;

use thiserror::Error;
use tracing::{debug, info, trace, warn};

use device::GamepadDevice;

/// Backend abstraction for a virtual gamepad device.
///
/// The production backend is [`GamepadDevice`] (uinput-backed). Tests can
/// substitute a fake that records emitted events without touching `/dev/uinput`,
/// which lets [`GamepadManager`]'s routing logic be exercised end-to-end.
pub trait VirtualGamepadBackend: Send {
    /// Emit a button event for the given raw browser button index.
    fn send_button(
        &mut self,
        button_idx: u8,
        pressed: bool,
        value: f32,
    ) -> Result<(), GamepadError>;
    /// Emit an axis movement event for the given raw browser axis index.
    fn send_axis(&mut self, axis_idx: u8, value: f32) -> Result<(), GamepadError>;
    /// Poll pending force-feedback play events (non-blocking).
    fn poll_ff_events(&mut self) -> Vec<HapticCommand>;
}

/// Maximum number of simultaneously connected virtual gamepads.
pub const MAX_GAMEPADS: u8 = 4;

/// Errors that can occur in the gamepad subsystem.
#[derive(Debug, Error)]
pub enum GamepadError {
    #[error("failed to open /dev/uinput: {0}")]
    UinputOpen(#[source] std::io::Error),

    #[error("failed to configure uinput device: {0}")]
    DeviceSetup(#[source] std::io::Error),

    #[error("failed to emit input event: {0}")]
    Emit(#[source] std::io::Error),

    #[error("gamepad index {0} is out of range (max {MAX_GAMEPADS})")]
    IndexOutOfRange(u8),

    #[error("gamepad index {0} is not connected")]
    NotConnected(u8),

    #[error("gamepad index {0} is already connected")]
    AlreadyConnected(u8),
}

/// Evdev capability declaration for a single gamepad button.
///
/// Received once at connect time as part of [`GamepadEvent::Connected`].
/// Stored by the device to look up evdev codes when raw-index poll events arrive.
#[derive(Debug, Clone)]
pub struct ButtonMapping {
    /// Linux `BTN_*` evdev key code.
    pub btn_code: u16,
    /// If set, the button also drives this `ABS_*` analog axis (e.g. LT/RT
    /// triggers in the standard layout drive `ABS_Z`/`ABS_RZ`).
    pub trigger_abs_code: Option<u16>,
}

/// Evdev capability declaration for a single gamepad axis.
///
/// Received once at connect time as part of [`GamepadEvent::Connected`].
/// Stored by the device to look up evdev codes when raw-index poll events arrive.
#[derive(Debug, Clone)]
pub struct AxisMapping {
    /// Linux `ABS_*` evdev absolute-axis code.
    pub abs_code: u16,
}

/// An event from the browser's Web Gamepad API to be applied to the virtual device.
#[derive(Debug, Clone)]
pub enum GamepadEvent {
    /// A new gamepad was connected in the browser.
    Connected {
        /// Gamepad slot index (0–3).
        index: u8,
        /// Human-readable name from the browser (e.g. `"Xbox 360 Controller"`).
        name: String,
        /// The `Gamepad.mapping` string from the browser (`"standard"` or `""`).
        mapping: String,
        /// Per-button capability declarations, indexed by browser button index.
        ///
        /// `None` means the controller layout is unknown; no virtual device will
        /// be created until a mapping is provided (user-defined mapping UI).
        /// Each inner `Option` may also be `None` for buttons skipped in the
        /// mapping wizard.
        buttons: Option<Vec<Option<ButtonMapping>>>,
        /// Per-axis capability declarations, indexed by browser axis index.
        ///
        /// `None` when `buttons` is `None`.  Each inner `Option` may be `None`
        /// for axes skipped in the mapping wizard.
        axes: Option<Vec<Option<AxisMapping>>>,
    },
    /// A gamepad was disconnected in the browser.
    Disconnected {
        /// Gamepad slot index (0–3).
        index: u8,
    },
    /// A button changed state.
    Button {
        /// Gamepad slot index (0–3).
        index: u8,
        /// Raw browser button index.  Looked up against the stored capability
        /// declaration to obtain the evdev `BTN_*` code.
        button: u8,
        /// Analog value in the range 0.0–1.0.
        value: f32,
        /// Whether the button is considered pressed.
        pressed: bool,
    },
    /// An axis changed value.
    Axis {
        /// Gamepad slot index (0–3).
        index: u8,
        /// Raw browser axis index.  Looked up against the stored capability
        /// declaration to obtain the evdev `ABS_*` code.
        axis: u8,
        /// Normalised value in the range −1.0 to 1.0.
        value: f32,
    },
}

/// A haptic (rumble) command produced when a Linux application plays a
/// force-feedback effect on one of the virtual gamepad devices.
///
/// Magnitudes are in the range `0.0` (no vibration) to `1.0` (maximum).
#[derive(Debug, Clone)]
pub struct HapticCommand {
    /// Low-frequency (strong) motor magnitude, 0.0–1.0.
    pub strong_magnitude: f32,
    /// High-frequency (weak) motor magnitude, 0.0–1.0.
    pub weak_magnitude: f32,
    /// Requested effect duration in milliseconds.
    pub duration_ms: u32,
}

/// Manages up to [`MAX_GAMEPADS`] virtual uinput gamepad devices.
///
/// This type is `!Send`; run it inside [`tokio::task::spawn_blocking`].
pub struct GamepadManager {
    devices: HashMap<u8, Box<dyn VirtualGamepadBackend>>,
}

impl GamepadManager {
    /// Create a new manager.  This does **not** open `/dev/uinput` yet; devices
    /// are created on demand when [`GamepadEvent::Connected`] is received.
    pub fn new() -> Self {
        Self {
            devices: HashMap::new(),
        }
    }

    /// Process a single gamepad event, updating or creating virtual devices as
    /// needed.  Non-fatal errors (e.g. unknown button/axis index) are logged as
    /// warnings and silently dropped so that one bad message cannot stall input.
    pub fn handle_event(&mut self, event: GamepadEvent) {
        if let Err(err) = self.try_handle_event(event) {
            let connected: Vec<u8> = self.devices.keys().copied().collect();
            warn!("gamepad: {err} (connected indices: {connected:?})");
        }
    }

    fn try_handle_event(&mut self, event: GamepadEvent) -> Result<(), GamepadError> {
        match event {
            GamepadEvent::Connected {
                index,
                name,
                mapping,
                buttons,
                axes,
            } => {
                debug!("GamepadManager: Connected index={index} name={name:?} mapping={mapping:?}");
                self.connect(index, &name, &mapping, buttons, axes)
            }
            GamepadEvent::Disconnected { index } => {
                debug!("GamepadManager: Disconnected index={index}");
                self.disconnect(index)
            }
            GamepadEvent::Button {
                index,
                button,
                value,
                pressed,
            } => {
                trace!("GamepadManager: Button index={index} button={button} value={value} pressed={pressed}");
                self.button(index, button, value, pressed)
            }
            GamepadEvent::Axis { index, axis, value } => {
                trace!("GamepadManager: Axis index={index} axis={axis} value={value}");
                self.axis(index, axis, value)
            }
        }
    }

    fn connect(
        &mut self,
        index: u8,
        name: &str,
        mapping: &str,
        buttons: Option<Vec<Option<ButtonMapping>>>,
        axes: Option<Vec<Option<AxisMapping>>>,
    ) -> Result<(), GamepadError> {
        if index >= MAX_GAMEPADS {
            return Err(GamepadError::IndexOutOfRange(index));
        }
        let (Some(buttons), Some(axes)) = (buttons, axes) else {
            warn!("gamepad {index}: no mapping declaration (non-standard controller); skipping device creation");
            return Ok(());
        };
        if self.devices.contains_key(&index) {
            // Browser may re-send connected; treat as reconnect.
            warn!("gamepad {index}: already connected, replacing device");
            self.devices.remove(&index);
        }
        let device_name = truncate_device_name(index, name);
        let n_buttons = buttons.len();
        let n_axes = axes.len();
        let device = GamepadDevice::new(&device_name, buttons, axes)?;
        info!("gamepad {index}: virtual device created (mapping={mapping:?}, {n_buttons} buttons, {n_axes} axes)");
        self.devices.insert(index, Box::new(device));
        Ok(())
    }

    /// Insert a pre-built backend for the given index, bypassing uinput.
    ///
    /// Intended for tests: lets [`GamepadManager`]'s button/axis routing and
    /// haptic polling be exercised without `/dev/uinput`. Production code uses
    /// [`GamepadEvent::Connected`] which builds a real [`GamepadDevice`].
    #[doc(hidden)]
    pub fn insert_backend_for_test(&mut self, index: u8, backend: Box<dyn VirtualGamepadBackend>) {
        self.devices.insert(index, backend);
    }

    fn disconnect(&mut self, index: u8) -> Result<(), GamepadError> {
        if self.devices.remove(&index).is_some() {
            info!("gamepad {index}: virtual device removed");
        } else {
            debug!("gamepad {index}: disconnect received but device was not present");
        }
        Ok(())
    }

    fn button(
        &mut self,
        index: u8,
        button: u8,
        value: f32,
        pressed: bool,
    ) -> Result<(), GamepadError> {
        let dev = self
            .devices
            .get_mut(&index)
            .ok_or(GamepadError::NotConnected(index))?;
        dev.send_button(button, pressed, value)
    }

    fn axis(&mut self, index: u8, axis: u8, value: f32) -> Result<(), GamepadError> {
        let dev = self
            .devices
            .get_mut(&index)
            .ok_or(GamepadError::NotConnected(index))?;
        dev.send_axis(axis, value)
    }

    /// Poll all connected devices for pending force-feedback play events.
    ///
    /// Returns `(gamepad_index, command)` pairs for each `FF_RUMBLE` effect
    /// that a Linux application has triggered since the last call.  Should be
    /// called periodically (e.g. every ~16 ms) from the gamepad manager task.
    pub fn poll_haptic_commands(&mut self) -> Vec<(u8, HapticCommand)> {
        let mut out = Vec::new();
        for (&index, device) in &mut self.devices {
            for cmd in device.poll_ff_events() {
                out.push((index, cmd));
            }
        }
        out
    }
}

impl Default for GamepadManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Build the uinput device name for a gamepad slot and truncate it to fit.
///
/// uinput enforces `UINPUT_MAX_NAME_SIZE = 80` (`name.len() + 1 < 80`), so the
/// name must be at most 78 bytes. Truncation happens on a UTF-8 char boundary
/// so the evdev crate never panics on long controller names.
pub(crate) fn truncate_device_name(index: u8, name: &str) -> String {
    const MAX: usize = 78;
    let full = format!("Lumen Gamepad {index} ({name})");
    if full.len() <= MAX {
        return full;
    }
    // Find the last valid char boundary at or before MAX.
    let boundary = (0..=MAX)
        .rev()
        .find(|&i| full.is_char_boundary(i))
        .unwrap_or(0);
    full[..boundary].to_string()
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn short_name_is_used_verbatim() {
        assert_eq!(
            truncate_device_name(2, "Xbox 360 Controller"),
            "Lumen Gamepad 2 (Xbox 360 Controller)"
        );
    }

    #[test]
    fn long_ascii_name_is_truncated_to_78_bytes() {
        let name = "a".repeat(200);
        let out = truncate_device_name(0, &name);
        assert_eq!(out.len(), 78);
        assert!(out.starts_with("Lumen Gamepad 0 ("));
    }

    #[test]
    fn truncation_never_splits_a_utf8_char() {
        // Multi-byte chars straddling the 78-byte boundary.
        let name = "é".repeat(100); // é is 2 bytes each
        let out = truncate_device_name(1, &name);
        assert!(out.len() <= 78);
        assert!(std::str::from_utf8(out.as_bytes()).is_ok());
    }

    #[test]
    fn exactly_78_byte_name_is_not_truncated() {
        // "Lumen Gamepad 0 ()" is 18 bytes; pad name to reach exactly 78.
        let name = "x".repeat(78 - 18);
        let out = truncate_device_name(0, &name);
        assert_eq!(out.len(), 78);
        assert_eq!(out, format!("Lumen Gamepad 0 ({name})"));
    }
}

#[cfg(test)]
// Test code may use unwrap/expect freely — a failed assertion should panic.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod manager_tests {
    use super::*;

    #[test]
    fn disconnect_unknown_index_is_no_error() {
        let mut mgr = GamepadManager::new();
        // Should not panic or error — just logs at debug level.
        mgr.handle_event(GamepadEvent::Disconnected { index: 0 });
        assert!(mgr.devices.is_empty());
    }

    #[test]
    fn button_on_unknown_index_is_dropped() {
        let mut mgr = GamepadManager::new();
        // NotConnected error is logged and dropped, not propagated.
        mgr.handle_event(GamepadEvent::Button {
            index: 2,
            button: 0,
            value: 1.0,
            pressed: true,
        });
        assert!(mgr.devices.is_empty());
    }

    #[test]
    fn axis_on_unknown_index_is_dropped() {
        let mut mgr = GamepadManager::new();
        mgr.handle_event(GamepadEvent::Axis {
            index: 1,
            axis: 0,
            value: 0.5,
        });
        assert!(mgr.devices.is_empty());
    }

    #[test]
    fn connect_with_no_mapping_is_skipped() {
        let mut mgr = GamepadManager::new();
        // buttons/axes are None -> non-standard controller, no device created.
        mgr.handle_event(GamepadEvent::Connected {
            index: 0,
            name: "Unknown Controller".into(),
            mapping: String::new(),
            buttons: None,
            axes: None,
        });
        assert!(mgr.devices.is_empty());
    }

    #[test]
    fn poll_haptic_commands_empty_when_no_devices() {
        let mut mgr = GamepadManager::new();
        assert!(mgr.poll_haptic_commands().is_empty());
    }

    // ── Backend-injection tests (no uinput required) ────────────────────────

    /// Shared recorder handle: the manager owns one end, tests keep the other
    /// to assert what was routed.
    #[derive(Default)]
    struct RecordedEvents {
        buttons: Vec<(u8, bool, f32)>,
        axes: Vec<(u8, f32)>,
    }

    /// A [`VirtualGamepadBackend`] that records events into a shared recorder.
    struct SharedBackend(std::sync::Arc<std::sync::Mutex<RecordedEvents>>);

    impl VirtualGamepadBackend for SharedBackend {
        fn send_button(&mut self, b: u8, p: bool, v: f32) -> Result<(), GamepadError> {
            self.0.lock().unwrap().buttons.push((b, p, v));
            Ok(())
        }
        fn send_axis(&mut self, a: u8, v: f32) -> Result<(), GamepadError> {
            self.0.lock().unwrap().axes.push((a, v));
            Ok(())
        }
        fn poll_ff_events(&mut self) -> Vec<HapticCommand> {
            Vec::new()
        }
    }

    fn shared_backend() -> (
        std::sync::Arc<std::sync::Mutex<RecordedEvents>>,
        Box<dyn VirtualGamepadBackend>,
    ) {
        let recorder = std::sync::Arc::new(std::sync::Mutex::new(RecordedEvents::default()));
        (recorder.clone(), Box::new(SharedBackend(recorder)))
    }

    #[test]
    fn button_event_is_routed_to_matching_backend() {
        let mut mgr = GamepadManager::new();
        let (recorder, backend) = shared_backend();
        mgr.insert_backend_for_test(1, backend);

        mgr.handle_event(GamepadEvent::Button {
            index: 1,
            button: 3,
            value: 0.75,
            pressed: true,
        });

        let rec = recorder.lock().unwrap();
        assert_eq!(rec.buttons, vec![(3, true, 0.75)]);
    }

    #[test]
    fn axis_event_is_routed_to_matching_backend() {
        let mut mgr = GamepadManager::new();
        let (recorder, backend) = shared_backend();
        mgr.insert_backend_for_test(0, backend);

        mgr.handle_event(GamepadEvent::Axis {
            index: 0,
            axis: 2,
            value: -0.5,
        });

        let rec = recorder.lock().unwrap();
        assert_eq!(rec.axes, vec![(2, -0.5)]);
    }

    #[test]
    fn events_for_other_indices_do_not_reach_backend() {
        let mut mgr = GamepadManager::new();
        let (recorder, backend) = shared_backend();
        mgr.insert_backend_for_test(0, backend);

        // Button aimed at index 1 (no backend) must not reach index 0's device.
        mgr.handle_event(GamepadEvent::Button {
            index: 1,
            button: 0,
            value: 1.0,
            pressed: true,
        });

        let rec = recorder.lock().unwrap();
        assert!(
            rec.buttons.is_empty(),
            "event for unknown index leaked to backend"
        );
    }

    #[test]
    fn disconnect_removes_backend_and_stops_routing() {
        let mut mgr = GamepadManager::new();
        let (recorder, backend) = shared_backend();
        mgr.insert_backend_for_test(0, backend);

        mgr.handle_event(GamepadEvent::Disconnected { index: 0 });
        mgr.handle_event(GamepadEvent::Button {
            index: 0,
            button: 0,
            value: 1.0,
            pressed: true,
        });

        let rec = recorder.lock().unwrap();
        assert!(
            rec.buttons.is_empty(),
            "backend should be gone after disconnect"
        );
    }
}
