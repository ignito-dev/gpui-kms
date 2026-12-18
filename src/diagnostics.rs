//! Opt-in stderr diagnostics for the standalone examples.
//!
//! The library never installs a logger by itself. An example calls
//! [`install_example_logger`] explicitly before `application()`, so existing
//! consumers keep whatever logger they already configured.

use log::{Level, LevelFilter, Log, Metadata, Record, SetLoggerError};
use std::io::Write as _;

/// Whether a record belongs in a standalone example's captured console log.
///
/// The KMS session lifecycle stays visible: DRM selection, presentation
/// readiness, idle accounting, signals and ordered shutdown. Per-input
/// records are dropped because they can carry device identifiers, keys,
/// composition text or coordinates.
pub fn permits(target: &str, level: Level) -> bool {
    level <= Level::Info
        && target.starts_with("gpui_kms")
        && !target.starts_with("gpui_kms::input")
        && !target.starts_with("gpui_kms::first_touch")
        && !target.starts_with("gpui_kms::keyboard")
}

struct StderrLogger;

static LOGGER: StderrLogger = StderrLogger;

impl Log for StderrLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        permits(metadata.target(), metadata.level())
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            // A closed log sink must not interrupt display or console teardown.
            let _ = writeln!(
                std::io::stderr().lock(),
                "{} {}: {}",
                record.level(),
                record.target(),
                record.args()
            );
        }
    }

    fn flush(&self) {}
}

/// Install an INFO-level stderr logger for a standalone example.
///
/// Fails instead of replacing a logger that is already installed.
pub fn install_example_logger() -> Result<(), SetLoggerError> {
    log::set_logger(&LOGGER)?;
    log::set_max_level(LevelFilter::Info);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kms_lifecycle_is_visible_at_info() {
        for target in [
            "gpui_kms",
            "gpui_kms::display",
            "gpui_kms::event_loop",
            "gpui_kms::recovery",
            "gpui_kms::render",
            "gpui_kms::seat",
        ] {
            assert!(permits(target, Level::Info), "{target}");
            assert!(permits(target, Level::Warn), "{target}");
            assert!(permits(target, Level::Error), "{target}");
        }
    }

    #[test]
    fn per_input_detail_and_non_kms_targets_are_omitted() {
        for target in [
            "gpui_kms::input",
            "gpui_kms::input::touch",
            "gpui_kms::input_bridge",
            "gpui_kms::first_touch",
            "gpui_kms::keyboard",
            "hello::touch",
            "wgpu_hal",
        ] {
            assert!(!permits(target, Level::Info), "{target}");
        }
    }

    #[test]
    fn debug_and_trace_are_never_captured() {
        for level in [Level::Debug, Level::Trace] {
            assert!(!permits("gpui_kms::render", level), "{level}");
        }
    }
}
