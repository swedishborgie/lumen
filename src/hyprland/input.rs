use std::collections::BTreeSet;
use std::io::Write;
use std::os::fd::AsFd;

use anyhow::{Context, Result};
use lumen_compositor::InputEvent;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat};
use wayland_client::{delegate_noop, QueueHandle};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};
use xkbcommon::xkb;

use super::Capture;

pub(super) struct Seat {
    pointer: ZwlrVirtualPointerV1,
    keyboard: ZwpVirtualKeyboardV1,
    xkb: xkb::State,
    keys: BTreeSet<u32>,
    buttons: BTreeSet<u32>,
}

// Wayland expects an integer pixel within the output bounds, not a subpixel.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn pixel_coordinate(value: f64, extent: u32) -> u32 {
    value.clamp(0.0, f64::from(extent.saturating_sub(1))) as u32
}

impl Seat {
    pub(super) fn attach(
        globals: &GlobalList,
        qh: &QueueHandle<Capture>,
        seat: &wl_seat::WlSeat,
        output: &wl_output::WlOutput,
    ) -> Result<Self> {
        let vk: ZwpVirtualKeyboardManagerV1 = globals
            .bind(qh, 1..=1, ())
            .context("virtual keyboard is unavailable")?;
        let vp: ZwlrVirtualPointerManagerV1 = globals
            .bind(qh, 2..=2, ())
            .context("output-bound virtual pointer is unavailable")?;
        let keyboard = vk.create_virtual_keyboard(seat, qh, ());
        let pointer = vp.create_virtual_pointer_with_output(Some(seat), Some(output), qh, ());
        let keymap = xkb::Keymap::new_from_names(
            &xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            "evdev",
            "pc105",
            "us",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .context("could not load the US XKB keymap")?;
        let mut text = keymap
            .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
            .into_bytes();
        text.push(0);
        let mut file = tempfile::tempfile()?;
        file.write_all(&text)?;
        keyboard.keymap(
            wl_keyboard::KeymapFormat::XkbV1.into(),
            file.as_fd(),
            u32::try_from(text.len())?,
        );
        Ok(Self {
            pointer,
            keyboard,
            xkb: xkb::State::new(&keymap),
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
        })
    }

    fn key(&mut self, time: u32, scancode: u32, pressed: bool) {
        let changed = if pressed {
            self.keys.insert(scancode)
        } else {
            self.keys.remove(&scancode)
        };
        if !changed {
            return;
        }
        self.keyboard.key(time, scancode, u32::from(pressed));
        if self.xkb.update_key(
            xkb::Keycode::new(scancode + 8),
            if pressed {
                xkb::KeyDirection::Down
            } else {
                xkb::KeyDirection::Up
            },
        ) != 0
        {
            self.keyboard.modifiers(
                self.xkb.serialize_mods(xkb::STATE_MODS_DEPRESSED),
                self.xkb.serialize_mods(xkb::STATE_MODS_LATCHED),
                self.xkb.serialize_mods(xkb::STATE_MODS_LOCKED),
                self.xkb.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
            );
        }
    }

    fn button(&mut self, time: u32, code: u32, pressed: bool) {
        let changed = if pressed {
            self.buttons.insert(code)
        } else {
            self.buttons.remove(&code)
        };
        if changed {
            self.pointer.button(
                time,
                code,
                if pressed {
                    wl_pointer::ButtonState::Pressed
                } else {
                    wl_pointer::ButtonState::Released
                },
            );
            self.pointer.frame();
        }
    }

    pub(super) fn release_all(&mut self, time: u32) {
        while let Some(key) = self.keys.first().copied() {
            self.key(time, key, false);
        }
        while let Some(button) = self.buttons.first().copied() {
            self.button(time, button, false);
        }
    }

    pub(super) fn apply(&mut self, event: InputEvent, (width, height): (u32, u32), time: u32) {
        match event {
            InputEvent::KeyboardKey { scancode, state }
                if (1..=248).contains(&scancode) && state <= 1 =>
            {
                self.key(time, scancode, state == 1);
            }
            InputEvent::PointerMotion { x, y } if x.is_finite() && y.is_finite() => {
                self.pointer.motion_absolute(
                    time,
                    pixel_coordinate(x, width),
                    pixel_coordinate(y, height),
                    width,
                    height,
                );
                self.pointer.frame();
            }
            InputEvent::PointerMotionRelative { dx, dy } if dx.is_finite() && dy.is_finite() => {
                self.pointer
                    .motion(time, dx.clamp(-4096.0, 4096.0), dy.clamp(-4096.0, 4096.0));
                self.pointer.frame();
            }
            InputEvent::PointerButton { btn, state }
                if (272..=279).contains(&btn) && state <= 1 =>
            {
                self.button(time, btn, state == 1);
            }
            InputEvent::PointerAxis {
                x,
                y,
                source,
                v120_x,
                v120_y,
            } if x.is_finite() && y.is_finite() => {
                let wheel = source.as_deref() == Some("wheel");
                self.pointer.axis_source(if wheel {
                    wl_pointer::AxisSource::Wheel
                } else {
                    wl_pointer::AxisSource::Continuous
                });
                for (axis, delta, units) in [
                    (wl_pointer::Axis::HorizontalScroll, x, v120_x),
                    (wl_pointer::Axis::VerticalScroll, y, v120_y),
                ] {
                    let delta = delta.clamp(-4096.0, 4096.0);
                    let steps = units.unwrap_or(0).clamp(-1200, 1200) / 120;
                    if wheel && steps != 0 {
                        self.pointer.axis_discrete(time, axis, delta, steps);
                    } else if delta != 0.0 {
                        self.pointer.axis(time, axis, delta);
                    }
                }
                self.pointer.frame();
            }
            // No clipboard injection, gamepad devices, or changes to the local output.
            _ => {}
        }
    }
}

delegate_noop!(Capture: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(Capture: ignore ZwpVirtualKeyboardV1);
delegate_noop!(Capture: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(Capture: ignore ZwlrVirtualPointerV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_coordinate_clamps_to_bounds() {
        assert_eq!(pixel_coordinate(-5.0, 100), 0);
        assert_eq!(pixel_coordinate(150.0, 100), 99);
        assert_eq!(pixel_coordinate(50.5, 100), 50);
    }

    #[test]
    fn pixel_coordinate_handles_zero_extent() {
        // saturating_sub avoids underflow; clamp keeps the result at 0.
        assert_eq!(pixel_coordinate(10.0, 0), 0);
    }

    #[test]
    fn pixel_coordinate_truncates_toward_zero() {
        assert_eq!(pixel_coordinate(99.99, 100), 99);
        assert_eq!(pixel_coordinate(0.99, 100), 0);
    }
}
