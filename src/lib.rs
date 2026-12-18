//! Run one fullscreen [GPUI](https://gpui.rs/) window on a Linux DRM connector.
//!
//! Start on an active text console as an unprivileged user with a libseat
//! session, DRM master access and a Vulkan driver supporting direct display.
//! Call [`require_local_text_console`] before opening devices for an interactive
//! launch. Create the application on the main thread before spawning workers.
//!
//! ```no_run
//! use gpui_kms::{KmsOptions, application, require_local_text_console};
//!
//! # fn main() -> anyhow::Result<()> {
//! require_local_text_console()?;
//! let app = application(KmsOptions {
//!     device: Some("/dev/dri/card1".into()),
//!     connector: Some("DP-1".into()),
//!     ..Default::default()
//! })?;
//! // Use app.run(...) to open your GPUI window. See examples/standalone.rs.
//! # Ok(())
//! # }
//! ```
//!
//! Use the [`gpui`] re-export to keep your application and backend on the same
//! version. The API is experimental and supports a single active window.
pub mod diagnostics;
mod dispatcher;
mod display;
mod event_loop;
pub mod hold;
mod input;
mod input_bridge;
mod keyboard;
mod platform;
mod recovery;
mod render;
pub mod seat;
mod watchdog;
mod window;

use anyhow::{Context as _, Result, ensure};
use std::{path::PathBuf, rc::Rc, time::Duration};

pub use display::{DrmOutput, KmsDisplay, ScaleChoice};
pub use gpui;
pub use gpui_kms_mode::{ModeChoice, Timing};
pub use platform::KmsPlatform;

/// Configure the XKB keymap and repeat rate. The default layout is US English.
#[derive(Clone, Debug)]
pub struct KeyboardOptions {
    pub rules: String,
    pub model: String,
    pub layout: String,
    pub variant: String,
    pub options: Option<String>,
    pub repeat_delay: Duration,
    pub repeat_hz: u32,
}

impl Default for KeyboardOptions {
    fn default() -> Self {
        Self {
            rules: String::new(),
            model: String::new(),
            layout: "us".into(),
            variant: String::new(),
            options: None,
            repeat_delay: Duration::from_millis(600),
            repeat_hz: 25,
        }
    }
}

/// Select the display, input configuration and appearance for [`application`].
///
/// Set both output fields to restrict discovery to one connector. The library
/// reads these values directly. The examples parse the environment variables.
#[derive(Clone, Debug)]
pub struct KmsOptions {
    /// Primary node such as /dev/dri/card1. Otherwise scan cards in numeric order.
    pub device: Option<PathBuf>,
    /// Kernel connector name, e.g. DP-1.
    pub connector: Option<String>,
    /// DRM and Vulkan must both expose the selected resolution and refresh rate.
    pub mode: ModeChoice,
    /// Ratio of device pixels to logical pixels. Defaults to 1.0.
    pub scale: ScaleChoice,
    /// Initial GPUI appearance. Defaults to light.
    pub appearance: gpui::WindowAppearance,
    /// Positive, finite text multiplier independent of display scale.
    pub text_scale_factor: f32,
    /// Load installed fonts. If disabled, supply your own fonts to GPUI.
    pub system_fonts: bool,
    /// Thresholds used by the GPUI gesture recognizer.
    pub gestures: gpui::GestureTuning,
    /// XKB layout, options and key repeat settings.
    pub keyboard: KeyboardOptions,
    /// Allow Ctrl+Alt+Fn to request a VT change through libseat.
    pub vt_switch: bool,
    /// Report an auto-hide preference to GPUI scrollable elements.
    pub auto_hide_scrollbars: bool,
}

impl Default for KmsOptions {
    fn default() -> Self {
        Self {
            device: None,
            connector: None,
            mode: ModeChoice::Auto,
            scale: ScaleChoice::default(),
            appearance: gpui::WindowAppearance::Light,
            text_scale_factor: 1.,
            system_fonts: true,
            gestures: gpui::GestureTuning::default(),
            keyboard: KeyboardOptions::default(),
            vt_switch: true,
            auto_hide_scrollbars: false,
        }
    }
}

impl KmsOptions {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.text_scale_factor.is_finite() && self.text_scale_factor > 0.,
            "invalid text scale"
        );
        self.scale.validate()?;
        if let ModeChoice::Exact { w, h, mhz } = self.mode {
            ensure!(
                w > 0 && h > 0 && mhz > 0,
                "invalid exact mode {:?}",
                self.mode
            );
        }
        Ok(())
    }
}

/// Construct on the main thread before spawning other threads, so all workers
/// inherit the blocked SIGINT/SIGTERM mask. Startup errors precede GPUI's
/// infallible Platform::run callback.
pub fn application(options: KmsOptions) -> Result<gpui::Application> {
    Ok(gpui::Application::with_platform(Rc::new(KmsPlatform::new(
        options,
    )?)))
}

/// Refuse to render without an active local Linux text VT.
///
/// This inspects the controlling terminal exactly like platform startup does,
/// but it never enters graphics mode or changes the console. Call it before
/// opening the seat or DRM device so a remote or headless launch fails closed.
pub fn require_local_text_console() -> Result<()> {
    crate::recovery::Console::capture()
        .context("inspect the controlling terminal")?
        .context("standalone rendering requires an active local Linux text VT")?;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct Startup {
    entry: Duration,
}

fn clock(id: libc::clockid_t) -> std::io::Result<Duration> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec to a valid local variable.
    if unsafe { libc::clock_gettime(id, &mut ts) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}

impl Startup {
    fn start() -> Result<Self> {
        let marks = Self {
            entry: clock(libc::CLOCK_MONOTONIC)?,
        };
        marks.record("application_entry", marks.entry);
        Ok(marks)
    }

    fn mark(&self, stage: &str) {
        match clock(libc::CLOCK_MONOTONIC) {
            Ok(time) => self.record(stage, time),
            Err(error) => log::warn!("stage={stage} monotonic unavailable: {error}"),
        }
    }

    fn record(&self, stage: &str, time: Duration) {
        let boot = clock(libc::CLOCK_BOOTTIME).map(|d| d.as_nanos());
        log::info!(
            "stage={stage} monotonic_ns={} elapsed_ns={} boottime_ns={}",
            time.as_nanos(),
            time.saturating_sub(self.entry).as_nanos(),
            boot.map_or_else(|_| "unavailable".into(), |ns| ns.to_string())
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_configuration_fails_before_seat_access() {
        for bad in [0., -1., f32::NAN, f32::INFINITY] {
            let options = KmsOptions {
                scale: ScaleChoice::Fixed(bad),
                ..Default::default()
            };
            assert!(
                application(options)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("scale")
            );
        }
    }

    #[test]
    fn startup_uses_linux_monotonic_and_boot_clocks() {
        let start = Startup::start().unwrap();
        assert!(clock(libc::CLOCK_MONOTONIC).unwrap() >= start.entry);
        assert!(clock(libc::CLOCK_BOOTTIME).unwrap() >= start.entry);
    }
}
