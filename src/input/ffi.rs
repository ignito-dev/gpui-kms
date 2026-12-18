//! Minimal hand-written libinput bindings.
//!
//! The Rust libinput crate is not part of the pinned dependency set, so the
//! few declarations the KMS backend needs are written here against the
//! system `libinput.h` (MIT licensed). Only types and functions listed below
//! are used; everything is opaque and owned by the libinput context.

#![allow(non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::{c_char, c_int, c_void};

#[repr(C)]
pub struct libinput {
    _private: [u8; 0],
}
#[repr(C)]
pub struct libinput_device {
    _private: [u8; 0],
}
#[repr(C)]
pub struct libinput_event {
    _private: [u8; 0],
}
#[repr(C)]
pub struct libinput_event_keyboard {
    _private: [u8; 0],
}
#[repr(C)]
pub struct libinput_event_pointer {
    _private: [u8; 0],
}
#[repr(C)]
pub struct libinput_event_touch {
    _private: [u8; 0],
}
#[repr(C)]
pub struct udev {
    _private: [u8; 0],
}

pub type libinput_event_type = c_int;

pub const LIBINPUT_EVENT_NONE: libinput_event_type = 0;
pub const LIBINPUT_EVENT_DEVICE_ADDED: libinput_event_type = 1;
pub const LIBINPUT_EVENT_DEVICE_REMOVED: libinput_event_type = 2;
pub const LIBINPUT_EVENT_KEYBOARD_KEY: libinput_event_type = 300;
pub const LIBINPUT_EVENT_POINTER_MOTION: libinput_event_type = 400;
pub const LIBINPUT_EVENT_POINTER_MOTION_ABSOLUTE: libinput_event_type = 401;
pub const LIBINPUT_EVENT_POINTER_BUTTON: libinput_event_type = 402;
pub const LIBINPUT_EVENT_POINTER_AXIS: libinput_event_type = 403;
pub const LIBINPUT_EVENT_POINTER_SCROLL_WHEEL: libinput_event_type = 404;
pub const LIBINPUT_EVENT_POINTER_SCROLL_FINGER: libinput_event_type = 405;
pub const LIBINPUT_EVENT_POINTER_SCROLL_CONTINUOUS: libinput_event_type = 406;
pub const LIBINPUT_EVENT_TOUCH_DOWN: libinput_event_type = 500;
pub const LIBINPUT_EVENT_TOUCH_UP: libinput_event_type = 501;
pub const LIBINPUT_EVENT_TOUCH_MOTION: libinput_event_type = 502;
pub const LIBINPUT_EVENT_TOUCH_CANCEL: libinput_event_type = 503;
pub const LIBINPUT_EVENT_TOUCH_FRAME: libinput_event_type = 504;

pub const LIBINPUT_DEVICE_CAP_KEYBOARD: c_int = 0;
pub const LIBINPUT_DEVICE_CAP_POINTER: c_int = 1;
pub const LIBINPUT_DEVICE_CAP_TOUCH: c_int = 2;

pub const LIBINPUT_KEY_STATE_RELEASED: c_int = 0;
pub const LIBINPUT_KEY_STATE_PRESSED: c_int = 1;
pub const LIBINPUT_BUTTON_STATE_RELEASED: c_int = 0;
pub const LIBINPUT_BUTTON_STATE_PRESSED: c_int = 1;

pub const LIBINPUT_POINTER_AXIS_SCROLL_VERTICAL: c_int = 0;
pub const LIBINPUT_POINTER_AXIS_SCROLL_HORIZONTAL: c_int = 1;

/// libinput's device-opening hooks. KMS routes both through libseat.
#[repr(C)]
pub struct libinput_interface {
    pub open_restricted: Option<
        unsafe extern "C" fn(path: *const c_char, flags: c_int, user_data: *mut c_void) -> c_int,
    >,
    pub close_restricted: Option<unsafe extern "C" fn(fd: c_int, user_data: *mut c_void)>,
}

#[link(name = "input")]
unsafe extern "C" {
    pub fn libinput_udev_create_context(
        interface: *const libinput_interface,
        user_data: *mut c_void,
        udev: *mut udev,
    ) -> *mut libinput;
    pub fn libinput_udev_assign_seat(li: *mut libinput, seat_id: *const c_char) -> c_int;
    pub fn libinput_get_fd(li: *mut libinput) -> c_int;
    pub fn libinput_dispatch(li: *mut libinput) -> c_int;
    pub fn libinput_get_event(li: *mut libinput) -> *mut libinput_event;
    pub fn libinput_next_event_type(li: *mut libinput) -> libinput_event_type;
    pub fn libinput_event_destroy(event: *mut libinput_event);
    pub fn libinput_suspend(li: *mut libinput);
    pub fn libinput_resume(li: *mut libinput) -> c_int;
    pub fn libinput_unref(li: *mut libinput) -> *mut libinput;

    pub fn libinput_event_get_type(event: *mut libinput_event) -> libinput_event_type;
    pub fn libinput_event_get_device(event: *mut libinput_event) -> *mut libinput_device;
    pub fn libinput_event_get_keyboard_event(
        event: *mut libinput_event,
    ) -> *mut libinput_event_keyboard;
    pub fn libinput_event_get_pointer_event(
        event: *mut libinput_event,
    ) -> *mut libinput_event_pointer;
    pub fn libinput_event_get_touch_event(event: *mut libinput_event) -> *mut libinput_event_touch;

    pub fn libinput_event_keyboard_get_key(event: *mut libinput_event_keyboard) -> u32;
    pub fn libinput_event_keyboard_get_key_state(event: *mut libinput_event_keyboard) -> c_int;
    pub fn libinput_event_keyboard_get_time(event: *mut libinput_event_keyboard) -> u32;

    pub fn libinput_event_pointer_get_dx(event: *mut libinput_event_pointer) -> f64;
    pub fn libinput_event_pointer_get_dy(event: *mut libinput_event_pointer) -> f64;
    pub fn libinput_event_pointer_get_absolute_x_transformed(
        event: *mut libinput_event_pointer,
        width: u32,
    ) -> f64;
    pub fn libinput_event_pointer_get_absolute_y_transformed(
        event: *mut libinput_event_pointer,
        height: u32,
    ) -> f64;
    pub fn libinput_event_pointer_get_button(event: *mut libinput_event_pointer) -> u32;
    pub fn libinput_event_pointer_get_button_state(event: *mut libinput_event_pointer) -> c_int;
    pub fn libinput_event_pointer_has_axis(
        event: *mut libinput_event_pointer,
        axis: c_int,
    ) -> c_int;
    pub fn libinput_event_pointer_get_scroll_value(
        event: *mut libinput_event_pointer,
        axis: c_int,
    ) -> f64;
    pub fn libinput_event_pointer_get_scroll_value_v120(
        event: *mut libinput_event_pointer,
        axis: c_int,
    ) -> f64;

    pub fn libinput_event_touch_get_slot(event: *mut libinput_event_touch) -> c_int;
    pub fn libinput_event_touch_get_seat_slot(event: *mut libinput_event_touch) -> c_int;
    pub fn libinput_event_touch_get_x_transformed(
        event: *mut libinput_event_touch,
        width: u32,
    ) -> f64;
    pub fn libinput_event_touch_get_y_transformed(
        event: *mut libinput_event_touch,
        height: u32,
    ) -> f64;
    pub fn libinput_event_touch_get_time(event: *mut libinput_event_touch) -> u32;

    pub fn libinput_device_get_sysname(device: *mut libinput_device) -> *const c_char;
    pub fn libinput_device_get_name(device: *mut libinput_device) -> *const c_char;
    pub fn libinput_device_has_capability(device: *mut libinput_device, cap: c_int) -> c_int;
}

pub unsafe fn device_id(device: *mut libinput_device) -> u64 {
    device as usize as u64
}

pub unsafe fn device_name(device: *mut libinput_device, sysname: bool) -> String {
    // SAFETY: device is valid for this call; the returned string is owned by it.
    let ptr = unsafe {
        if sysname {
            libinput_device_get_sysname(device)
        } else {
            libinput_device_get_name(device)
        }
    };
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: libinput returns a NUL-terminated string owned by the device,
    // which outlives this borrow.
    unsafe { std::ffi::CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}
