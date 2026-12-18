//! Run as an ordinary user on the active text VT from the project root.
//! timeout 10s cargo run --locked --example seat_smoke -- --open-touch /dev/input/eventN
//! Build first. This checks seat access only and never reads input events.
use anyhow::{Context, Result, ensure};
use gpui_kms::seat::Session;
use std::{ffi::OsStr, path::Path};

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    ensure!(
        args.len() == 2 && args[0] == "--open-touch",
        "usage: seat_smoke --open-touch /dev/input/eventN"
    );
    let path = Path::new(&args[1]);
    let event = path
        .to_str()
        .and_then(|s| s.strip_prefix("/dev/input/event"))
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .context("expected an explicit /dev/input/eventN")?;
    let tty = std::fs::read_link("/proc/self/fd/0")?;
    let active =
        std::fs::read_to_string("/sys/class/tty/tty0/active").context("identify active VT")?;
    ensure!(
        tty == Path::new("/dev").join(active.trim())
            && std::env::var_os("SSH_CONNECTION").is_none()
            && std::env::var_os("SSH_TTY").is_none(),
        "requires stdin on the active local VT"
    );

    let device = udev::Device::from_subsystem_sysname("input".into(), format!("event{event}"))?;
    ensure!(
        device.devnode() == Some(path)
            && device.property_value("ID_INPUT_TOUCHSCREEN") == Some(OsStr::new("1")),
        "{} is not a udev-classified touchscreen",
        path.display()
    );
    let session = Session::open()?;
    ensure!(
        device
            .property_value("ID_SEAT")
            .unwrap_or(OsStr::new("seat0"))
            == session.name(),
        "touchscreen belongs to a different seat"
    );
    session.open_device(path)?.close()?;
    println!(
        "libseat {} opened and closed {}",
        session.name(),
        path.display()
    );
    Ok(())
}
