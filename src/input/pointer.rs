//! Pointer position, buttons, click counting and scroll translation.
//!
//! Click counting and the click-distance helper are adapted from
//! `gpui_platform_linux` 0.3.0 (`src/linux/platform.rs` and the X11 backend).
//! Copyright 2022 - 2025 Zed Industries, Inc. Licensed under Apache-2.0, see
//! LICENSE-APACHE.

use crate::input::mapping::InputMapping;
use gpui::{
    Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, NavigationDirection,
    Pixels, PlatformInput, Point, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase, point, px,
};
use std::time::{Duration, Instant};

/// A wheel notch is three lines, as in the Linux desktop backend.
pub const SCROLL_LINES: f32 = 3.0;
pub const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(400);
pub const DOUBLE_CLICK_DISTANCE: Pixels = px(5.0);
/// A cancelled release is reported outside the window so GPUI cannot treat it
/// as a click on the control under the pointer.
const CANCELLED_POSITION: Point<Pixels> = point(px(-1.0), px(-1.0));

/// Linux input event button codes.
pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;
pub const BTN_SIDE: u32 = 0x113;
pub const BTN_EXTRA: u32 = 0x114;

pub fn mouse_button(code: u32) -> Option<MouseButton> {
    match code {
        BTN_LEFT => Some(MouseButton::Left),
        BTN_RIGHT => Some(MouseButton::Right),
        BTN_MIDDLE => Some(MouseButton::Middle),
        BTN_SIDE => Some(MouseButton::Navigate(NavigationDirection::Back)),
        BTN_EXTRA => Some(MouseButton::Navigate(NavigationDirection::Forward)),
        _ => None,
    }
}

pub fn is_within_click_distance(a: Point<Pixels>, b: Point<Pixels>) -> bool {
    let diff = a - b;
    diff.x.abs() <= DOUBLE_CLICK_DISTANCE && diff.y.abs() <= DOUBLE_CLICK_DISTANCE
}

#[derive(Clone, Copy, Debug)]
struct ClickRecord {
    time: Instant,
    button: MouseButton,
    position: Point<Pixels>,
    count: usize,
}

/// Pointer state shared by relative and absolute devices on the seat.
#[derive(Debug, Default)]
pub struct PointerState {
    position: Point<Pixels>,
    /// Buttons in press order. The last one is the one reported for drags.
    buttons: Vec<MouseButton>,
    last_click: Option<ClickRecord>,
    scroll_active: bool,
}

impl PointerState {
    pub fn position(&self) -> Point<Pixels> {
        self.position
    }

    pub fn set_position(&mut self, position: Point<Pixels>, mapping: InputMapping) {
        self.position = mapping.clamp(position);
    }

    pub fn pressed_button(&self) -> Option<MouseButton> {
        self.buttons.last().copied()
    }

    pub fn motion_relative(
        &mut self,
        dx: f32,
        dy: f32,
        mapping: InputMapping,
        modifiers: Modifiers,
    ) -> MouseMoveEvent {
        let delta = mapping.map_delta(dx, dy);
        self.set_position(self.position + delta, mapping);
        MouseMoveEvent {
            position: self.position,
            pressed_button: self.pressed_button(),
            modifiers,
        }
    }

    pub fn motion_absolute(
        &mut self,
        x: f32,
        y: f32,
        mapping: InputMapping,
        modifiers: Modifiers,
    ) -> MouseMoveEvent {
        self.set_position(mapping.map(x, y), mapping);
        MouseMoveEvent {
            position: self.position,
            pressed_button: self.pressed_button(),
            modifiers,
        }
    }

    /// Press or release one button. Returns the GPUI event for the change.
    pub fn button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        now: Instant,
        modifiers: Modifiers,
    ) -> Option<PlatformInput> {
        if pressed {
            if self.buttons.contains(&button) {
                return None;
            }
            self.buttons.push(button);
            let count = match self.last_click {
                Some(previous)
                    if now.duration_since(previous.time) < DOUBLE_CLICK_INTERVAL
                        && previous.button == button
                        && is_within_click_distance(previous.position, self.position) =>
                {
                    previous.count + 1
                }
                _ => 1,
            };
            self.last_click = Some(ClickRecord {
                time: now,
                button,
                position: self.position,
                count,
            });
            Some(PlatformInput::MouseDown(MouseDownEvent {
                button,
                position: self.position,
                modifiers,
                click_count: count,
                first_mouse: false,
            }))
        } else {
            let index = self.buttons.iter().position(|pressed| *pressed == button)?;
            self.buttons.remove(index);
            let click_count = self
                .last_click
                .filter(|record| record.button == button)
                .map_or(1, |record| record.count);
            Some(PlatformInput::MouseUp(MouseUpEvent {
                button,
                position: self.position,
                modifiers,
                click_count,
            }))
        }
    }

    /// Release every held button once, for device removal or session loss.
    /// The synthetic release is cancelled: it ends GPUI's pressed state
    /// without activating the control under the pointer.
    pub fn release_all(&mut self, modifiers: Modifiers) -> Vec<PlatformInput> {
        let buttons = self.buttons.clone();
        self.release_buttons(&buttons, modifiers, true)
    }

    /// Release only the buttons in `buttons`, keeping other devices' presses.
    /// A cancelled release is placed outside the window so it cannot click.
    pub fn release_buttons(
        &mut self,
        buttons: &[MouseButton],
        modifiers: Modifiers,
        cancelled: bool,
    ) -> Vec<PlatformInput> {
        let position = if cancelled {
            CANCELLED_POSITION
        } else {
            self.position
        };
        let mut released = Vec::new();
        for button in buttons {
            let Some(index) = self.buttons.iter().position(|pressed| pressed == button) else {
                continue;
            };
            self.buttons.remove(index);
            released.push(PlatformInput::MouseUp(MouseUpEvent {
                button: *button,
                position,
                modifiers,
                click_count: if cancelled { 0 } else { 1 },
            }));
        }
        if self.buttons.is_empty() {
            self.scroll_active = false;
        }
        released
    }

    /// Forget click history without synthesizing releases.
    pub fn reset(&mut self) {
        self.buttons.clear();
        self.last_click = None;
        self.scroll_active = false;
    }

    /// A wheel event: `v120` values are 120 per notch.
    pub fn scroll_wheel(
        &mut self,
        horizontal_v120: f32,
        vertical_v120: f32,
        mapping: InputMapping,
        modifiers: Modifiers,
    ) -> ScrollEvent {
        let (dx, dy) = mapping.rotate_delta(horizontal_v120, vertical_v120);
        ScrollEvent {
            position: self.position,
            delta: ScrollDelta::Lines(point(dx / 120. * SCROLL_LINES, dy / 120. * SCROLL_LINES)),
            modifiers,
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        }
    }

    /// A finger or continuous scroll in pixels. A zero delta ends the
    /// gesture, so GPUI sees Started, Moved and Ended exactly once.
    pub fn scroll_pixels(
        &mut self,
        dx: f32,
        dy: f32,
        mapping: InputMapping,
        modifiers: Modifiers,
    ) -> ScrollEvent {
        let (dx, dy) = mapping.rotate_delta(dx, dy);
        let (dx, dy) = (dx / mapping.scale(), dy / mapping.scale());
        let phase = if dx == 0. && dy == 0. {
            self.scroll_active = false;
            TouchPhase::Ended
        } else if self.scroll_active {
            TouchPhase::Moved
        } else {
            self.scroll_active = true;
            TouchPhase::Started
        };
        ScrollEvent {
            position: self.position,
            delta: ScrollDelta::Pixels(point(px(dx), px(dy))),
            modifiers,
            touch_phase: phase,
            source: ScrollSource::Pointer,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::mapping::Rotation;

    fn mapping() -> InputMapping {
        InputMapping::new(100., 50., 1., Rotation::None).unwrap()
    }

    #[test]
    fn relative_motion_accumulates_and_clamps() {
        let mut pointer = PointerState::default();
        let modifiers = Modifiers::default();
        pointer.motion_relative(10., 10., mapping(), modifiers);
        assert_eq!(pointer.position(), point(px(10.), px(10.)));
        pointer.motion_relative(1000., 1000., mapping(), modifiers);
        assert_eq!(pointer.position(), point(px(100.), px(50.)));
        pointer.motion_relative(-1000., -1000., mapping(), modifiers);
        assert_eq!(pointer.position(), point(px(0.), px(0.)));
    }

    #[test]
    fn absolute_motion_is_rotated_and_scaled() {
        let mapping = InputMapping::new(100., 50., 2., Rotation::Clockwise90).unwrap();
        let mut pointer = PointerState::default();
        let event = pointer.motion_absolute(0., 0., mapping, Modifiers::default());
        // Top-left rotates to top-right of a 25 x 50 logical screen.
        assert_eq!(event.position, point(px(25.), px(0.)));
    }

    #[test]
    fn click_counting_uses_interval_button_and_distance() {
        let mut pointer = PointerState::default();
        let modifiers = Modifiers::default();
        let start = Instant::now();
        let count = |input: PlatformInput| match input {
            PlatformInput::MouseDown(event) => event.click_count,
            _ => panic!("expected mouse down"),
        };
        let first = pointer
            .button(MouseButton::Left, true, start, modifiers)
            .unwrap();
        assert_eq!(count(first), 1);
        pointer
            .button(MouseButton::Left, false, start, modifiers)
            .unwrap();
        let second = pointer
            .button(
                MouseButton::Left,
                true,
                start + Duration::from_millis(100),
                modifiers,
            )
            .unwrap();
        assert_eq!(count(second), 2);
        pointer
            .button(MouseButton::Left, false, start, modifiers)
            .unwrap();
        // Too far away.
        pointer.set_position(point(px(50.), px(0.)), mapping());
        let far = pointer
            .button(
                MouseButton::Left,
                true,
                start + Duration::from_millis(200),
                modifiers,
            )
            .unwrap();
        assert_eq!(count(far), 1);
        // A different button starts over.
        let other = pointer
            .button(
                MouseButton::Right,
                true,
                start + Duration::from_millis(250),
                modifiers,
            )
            .unwrap();
        assert_eq!(count(other), 1);
        pointer.button(
            MouseButton::Right,
            false,
            start + Duration::from_millis(250),
            modifiers,
        );
        // Too late.
        let late = pointer
            .button(
                MouseButton::Right,
                true,
                start + Duration::from_secs(2),
                modifiers,
            )
            .unwrap();
        assert_eq!(count(late), 1);
    }

    #[test]
    fn duplicate_presses_and_unmatched_releases_are_ignored() {
        let mut pointer = PointerState::default();
        let now = Instant::now();
        let modifiers = Modifiers::default();
        assert!(
            pointer
                .button(MouseButton::Left, true, now, modifiers)
                .is_some()
        );
        assert!(
            pointer
                .button(MouseButton::Left, true, now, modifiers)
                .is_none()
        );
        assert!(
            pointer
                .button(MouseButton::Right, false, now, modifiers)
                .is_none()
        );
        let move_event = pointer.motion_relative(1., 1., mapping(), modifiers);
        assert_eq!(move_event.pressed_button, Some(MouseButton::Left));
    }

    #[test]
    fn release_all_handles_each_button_once() {
        let mut pointer = PointerState::default();
        let now = Instant::now();
        let modifiers = Modifiers::default();
        pointer.button(MouseButton::Left, true, now, modifiers);
        pointer.button(MouseButton::Right, true, now, modifiers);
        let released = pointer.release_all(modifiers);
        assert_eq!(released.len(), 2);
        assert!(released.iter().all(|input| matches!(
            input,
            PlatformInput::MouseUp(event)
                if event.position == CANCELLED_POSITION && event.click_count == 0
        )));
        assert!(pointer.release_all(modifiers).is_empty());
        assert_eq!(pointer.pressed_button(), None);
    }

    #[test]
    fn releasing_one_device_keeps_another_devices_button() {
        let mut pointer = PointerState::default();
        let now = Instant::now();
        let modifiers = Modifiers::default();
        pointer.button(MouseButton::Left, true, now, modifiers);
        pointer.button(MouseButton::Right, true, now, modifiers);
        let released = pointer.release_buttons(&[MouseButton::Left], modifiers, true);
        assert_eq!(released.len(), 1);
        assert!(matches!(
            &released[0],
            PlatformInput::MouseUp(event) if event.button == MouseButton::Left
        ));
        assert_eq!(pointer.pressed_button(), Some(MouseButton::Right));
    }

    #[test]
    fn wheel_uses_lines_and_rotation() {
        let mut pointer = PointerState::default();
        let modifiers = Modifiers::default();
        let event = pointer.scroll_wheel(0., 120., mapping(), modifiers);
        match event.delta {
            ScrollDelta::Lines(delta) => assert_eq!((delta.x, delta.y), (0., SCROLL_LINES)),
            _ => panic!("expected lines"),
        }
        let rotated = InputMapping::new(100., 50., 1., Rotation::Clockwise90).unwrap();
        let event = pointer.scroll_wheel(0., 120., rotated, modifiers);
        match event.delta {
            ScrollDelta::Lines(delta) => assert_eq!((delta.x, delta.y), (-SCROLL_LINES, 0.)),
            _ => panic!("expected lines"),
        }
    }

    #[test]
    fn finger_scroll_is_scaled_to_logical_pixels() {
        let mut pointer = PointerState::default();
        let scaled = InputMapping::new(100., 50., 2., Rotation::None).unwrap();
        let event = pointer.scroll_pixels(10., -6., scaled, Modifiers::default());
        match event.delta {
            ScrollDelta::Pixels(delta) => {
                assert_eq!((delta.x.as_f32(), delta.y.as_f32()), (5., -3.))
            }
            _ => panic!("expected pixels"),
        }
    }

    #[test]
    fn finger_scroll_has_one_phase_sequence() {
        let mut pointer = PointerState::default();
        let modifiers = Modifiers::default();
        let phases = |pointer: &mut PointerState, dx, dy| {
            pointer
                .scroll_pixels(dx, dy, mapping(), modifiers)
                .touch_phase
        };
        assert_eq!(phases(&mut pointer, 1., 1.), TouchPhase::Started);
        assert_eq!(phases(&mut pointer, 2., 2.), TouchPhase::Moved);
        assert_eq!(phases(&mut pointer, 0., 0.), TouchPhase::Ended);
        assert_eq!(phases(&mut pointer, 1., 0.), TouchPhase::Started);
    }
}
