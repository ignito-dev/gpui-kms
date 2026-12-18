//! Input inventory, raw udev hints and session details. Effective libinput mapping is untested.
//!
//! Device classification comes from udev's database (`/run/udev/data/c<major>:<minor>`),
//! which is what libinput reads through libudev. Reading it directly keeps the probe free
//! of C link dependencies, so it cross-compiles and runs on minimal images.

use std::{
    ffi::CString,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

use crate::report::{InputAxis, InputDevice, SeatReport};

/// The udev properties libinput uses to classify a device.
const KINDS: [(&str, &str); 6] = [
    ("ID_INPUT_KEYBOARD", "keyboard"),
    ("ID_INPUT_MOUSE", "pointer"),
    ("ID_INPUT_TOUCHPAD", "touchpad"),
    ("ID_INPUT_TOUCHSCREEN", "touchscreen"),
    ("ID_INPUT_TABLET", "tablet"),
    ("ID_INPUT_JOYSTICK", "joystick"),
];

pub fn input_devices() -> Vec<InputDevice> {
    let Ok(entries) = std::fs::read_dir("/dev/input") else {
        return Vec::new();
    };
    let mut found: Vec<InputDevice> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("event"))
        })
        .map(|devnode| describe_input(&devnode))
        .collect();
    found.sort_by(|a, b| a.devnode.cmp(&b.devnode));
    found
}

fn describe_input(devnode: &Path) -> InputDevice {
    let mut device = classify(&udev_properties(devnode));
    device.devnode = devnode.display().to_string();
    device.axes = absolute_axes(devnode);
    device.readable = readable(devnode);
    device.name = devnode.file_name().and_then(|event| {
        let path = PathBuf::from("/sys/class/input")
            .join(event)
            .join("device/name");
        std::fs::read_to_string(path)
            .ok()
            .map(|n| n.trim().to_string())
    });
    device
}

fn classify(properties: &[(String, String)]) -> InputDevice {
    let property = |key: &str| {
        properties
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    let kinds = KINDS
        .iter()
        .filter(|(key, _)| property(key) == Some("1"))
        .map(|&(_, kind)| kind.to_string())
        .collect();
    InputDevice {
        seat: property("ID_SEAT").unwrap_or("seat0").to_string(),
        kinds,
        touchscreen: match property("ID_INPUT_TOUCHSCREEN") {
            Some("1") => Some(true),
            Some("0") => Some(false),
            None if property("ID_INPUT") == Some("1") => Some(false),
            _ => None,
        },
        calibration_matrix: property("LIBINPUT_CALIBRATION_MATRIX").map(str::to_owned),
        output_name: property("WL_OUTPUT").map(str::to_owned),
        bus: property("ID_BUS").map(str::to_owned),
        ..Default::default()
    }
}

// Read only capability metadata. Do not grab devices or consume input events.
fn absolute_axes(devnode: &Path) -> Option<Vec<InputAxis>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(devnode)
        .ok()?;
    let fd = file.as_raw_fd();
    let mut bits = 0u64;
    // SAFETY: EVIOCGBIT(EV_ABS, 8) writes at most eight bytes to bits.
    let result = unsafe { libc::ioctl(fd, libc::_IOR::<u64>(b'E'.into(), 0x20 + 3), &mut bits) };
    if result < 0 {
        return None;
    }
    let mut axes = Vec::new();
    for (code, name) in [
        (0, "ABS_X"),
        (1, "ABS_Y"),
        (0x2f, "ABS_MT_SLOT"),
        (0x35, "ABS_MT_POSITION_X"),
        (0x36, "ABS_MT_POSITION_Y"),
    ] {
        if bits & (1 << code) == 0 {
            continue;
        }
        let mut info = std::mem::MaybeUninit::<libc::input_absinfo>::uninit();
        let request = libc::_IOR::<libc::input_absinfo>(b'E'.into(), 0x40 + code);
        // SAFETY: EVIOCGABS writes one input_absinfo on success.
        if unsafe { libc::ioctl(fd, request, info.as_mut_ptr()) } < 0 {
            return None;
        }
        // SAFETY: the ioctl above succeeded.
        let info = unsafe { info.assume_init() };
        axes.push(InputAxis {
            name: name.into(),
            minimum: info.minimum,
            maximum: info.maximum,
            resolution: info.resolution,
        });
    }
    Some(axes)
}

/// The `E:` (property) lines of udev's database entry for a character device.
fn udev_properties(devnode: &Path) -> Vec<(String, String)> {
    let Ok(meta) = std::fs::metadata(devnode) else {
        return Vec::new();
    };
    let rdev = meta.rdev();
    let path = format!(
        "/run/udev/data/c{}:{}",
        libc::major(rdev),
        libc::minor(rdev)
    );
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.strip_prefix("E:"))
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn readable(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string for the duration of the call.
    unsafe { libc::access(path.as_ptr(), libc::R_OK) == 0 }
}

pub fn seat() -> SeatReport {
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    SeatReport {
        // SAFETY: geteuid has no preconditions and cannot fail.
        euid: unsafe { libc::geteuid() },
        user_groups: user_groups(),
        xdg_session_id: env("XDG_SESSION_ID"),
        xdg_seat: env("XDG_SEAT"),
        xdg_vtnr: env("XDG_VTNR"),
        active_vt: std::fs::read_to_string("/sys/class/tty/tty0/active")
            .ok()
            .map(|s| s.trim().to_string()),
        seatd_socket: Path::new("/run/seatd.sock").exists(),
        logind_running: Path::new("/run/systemd/seats").exists(),
    }
}

/// Names of the supplementary groups of this process.
fn user_groups() -> Vec<String> {
    // SAFETY: a zero-length query only returns the count.
    let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if count <= 0 {
        return Vec::new();
    }
    let mut gids = vec![0 as libc::gid_t; count as usize];
    // SAFETY: `gids` has room for `count` entries.
    let count = unsafe { libc::getgroups(count, gids.as_mut_ptr()) };
    if count < 0 {
        return Vec::new();
    }
    gids.truncate(count as usize);
    // Read /etc/group rather than calling getgrgid, which is not thread-safe and may
    // reach out to NSS services the probe has no business loading.
    let table = std::fs::read_to_string("/etc/group").unwrap_or_default();
    gids.iter()
        .map(|gid| {
            table
                .lines()
                .filter_map(|line| {
                    let mut fields = line.split(':');
                    let name = fields.next()?;
                    let id: libc::gid_t = fields.nth(1)?.parse().ok()?;
                    (id == *gid).then(|| name.to_string())
                })
                .next()
                .unwrap_or_else(|| gid.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touchscreen_hints_are_optional_and_preserved_verbatim() {
        let unclassified = classify(&[]);
        assert!(unclassified.touchscreen.is_none());
        assert!(unclassified.calibration_matrix.is_none());
        let device = classify(&[
            ("ID_INPUT_TOUCHSCREEN".into(), "1".into()),
            ("LIBINPUT_CALIBRATION_MATRIX".into(), "0 -1 1 1 0 0".into()),
            ("ID_BUS".into(), "i2c".into()),
            ("WL_OUTPUT".into(), "eDP-1".into()),
        ]);
        assert_eq!(device.touchscreen, Some(true));
        assert_eq!(device.kinds, ["touchscreen"]);
        assert_eq!(device.calibration_matrix.as_deref(), Some("0 -1 1 1 0 0"));
        assert_eq!(device.output_name.as_deref(), Some("eDP-1"));
        assert_eq!(device.bus.as_deref(), Some("i2c"));
    }
}
