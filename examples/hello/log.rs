//! Small bounded event log with timestamps relative to panel start.

use std::{
    collections::VecDeque,
    io::Write,
    sync::OnceLock,
    time::{Duration, Instant},
};

pub const DEFAULT_LIMIT: usize = 80;

static PANEL_STARTED: OnceLock<Instant> = OnceLock::new();

/// One monotonic origin for the UI log and the captured stderr lines, so a
/// mirrored action has the same relative timestamp in both.
fn panel_started() -> Instant {
    *PANEL_STARTED.get_or_init(Instant::now)
}

/// The panel mirrors its own actions under these targets. The sink treats
/// them as explicit operator-visible events, never as raw input.
const ACTION_TARGET_PREFIX: &str = "hello::";
const KMS_TARGET_PREFIX: &str = "gpui_kms";

fn action_target(kind: LogKind) -> &'static str {
    match kind {
        LogKind::Touch => "hello::touch",
        LogKind::Press => "hello::press",
        LogKind::Tap => "hello::tap",
        LogKind::Animation => "hello::animation",
        LogKind::System => "hello::system",
    }
}

/// Whether a record belongs in the captured stderr stream.
///
/// Only KMS lifecycle, frame/timing, restoration and explicit panel actions
/// pass. Raw input device identity, per-event input logs and Debug/Trace dumps
/// are excluded: they can carry keys, composition text, coordinates or device
/// identifiers and they flood a captured console log.
fn permits(target: &str, level: ::log::Level, message: &str) -> bool {
    if level > ::log::Level::Info {
        return false;
    }
    if target.starts_with(ACTION_TARGET_PREFIX) {
        return true;
    }
    if !target.starts_with(KMS_TARGET_PREFIX) {
        return false;
    }
    !message.starts_with("input device added") && !message.starts_with("input device removed")
}

fn kind_for(target: &str, message: &str) -> LogKind {
    if let Some(name) = target.strip_prefix(ACTION_TARGET_PREFIX) {
        return match name {
            "touch" => LogKind::Touch,
            "press" => LogKind::Press,
            "tap" => LogKind::Tap,
            "animation" => LogKind::Animation,
            _ => LogKind::System,
        };
    }
    if message.starts_with("KMS loop wakeups")
        || message.contains("present_return")
        || message.contains("frame_callback")
    {
        LogKind::Animation
    } else {
        LogKind::System
    }
}

/// One captured line in the same shape as an [`EventLog`] row.
fn format_record(at: Duration, kind: LogKind, text: &str) -> String {
    format!("{} {} {text}\n", format_elapsed(at), kind.label())
}

/// Synchronous `::log::Log` sink for the hello panel.
///
/// It writes a bounded, filtered line per record to stderr, independently
/// of async runtimes, GPUI and the panel's
/// [`EventLog`]. `write_all` under the stderr lock keeps lines whole; I/O
/// errors are ignored because logging must not fail the panel.
struct PanelLogger {
    started: Instant,
}

impl PanelLogger {
    fn new() -> Self {
        Self {
            started: panel_started(),
        }
    }
}

impl ::log::Log for PanelLogger {
    fn enabled(&self, metadata: &::log::Metadata) -> bool {
        metadata.level() <= ::log::Level::Info
            && (metadata.target().starts_with(KMS_TARGET_PREFIX)
                || metadata.target().starts_with(ACTION_TARGET_PREFIX))
    }

    fn log(&self, record: &::log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let message = record.args().to_string();
        if !permits(record.target(), record.level(), &message) {
            return;
        }
        let line = format_record(
            self.started.elapsed(),
            kind_for(record.target(), &message),
            &message,
        );
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(line.as_bytes());
        let _ = stderr.flush();
    }

    fn flush(&self) {
        let _ = std::io::stderr().flush();
    }
}

/// Install the panel sink. Call once, before `application()`, so KMS startup
/// records are captured too.
pub fn install() -> Result<(), ::log::SetLoggerError> {
    ::log::set_boxed_logger(Box::new(PanelLogger::new()))?;
    ::log::set_max_level(::log::LevelFilter::Info);
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogKind {
    Touch,
    Press,
    Tap,
    Animation,
    System,
}

impl LogKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Touch => "TOUCH",
            Self::Press => "PRESS",
            Self::Tap => "TAP",
            Self::Animation => "ANIM",
            Self::System => "SYS",
        }
    }
}

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub at: Duration,
    pub kind: LogKind,
    pub text: String,
}

/// Bounded, newest-last log. The UI displays it newest first.
pub struct EventLog {
    started: Instant,
    entries: VecDeque<LogEntry>,
    limit: usize,
    dropped: usize,
}

impl EventLog {
    pub fn new() -> Self {
        Self::with_limit(DEFAULT_LIMIT)
    }

    pub fn with_limit(limit: usize) -> Self {
        Self {
            started: panel_started(),
            entries: VecDeque::new(),
            limit: limit.max(1),
            dropped: 0,
        }
    }

    pub fn push(&mut self, kind: LogKind, text: impl Into<String>) {
        self.push_at(kind, text, self.started.elapsed());
    }

    pub fn push_at(&mut self, kind: LogKind, text: impl Into<String>, at: Duration) {
        if self.entries.len() == self.limit {
            self.entries.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.entries.push_back(LogEntry {
            at,
            kind,
            text: text.into(),
        });
    }

    /// Record an explicit panel action in the UI log and mirror it to the
    /// captured stderr sink with the same timestamp, kind and text.
    pub fn push_action(&mut self, kind: LogKind, text: impl Into<String>) {
        let text = text.into();
        ::log::info!(target: action_target(kind), "{text}");
        self.push(kind, text);
    }

    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &LogEntry> {
        self.entries.iter()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn dropped(&self) -> usize {
        self.dropped
    }
}

impl Default for EventLog {
    fn default() -> Self {
        Self::new()
    }
}

/// Fixed-width relative timestamp, e.g. `+ 1.234s` or `+61.500s`.
pub fn format_elapsed(elapsed: Duration) -> String {
    format!("+{:>6.3}s", elapsed.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_timestamps_are_fixed_width() {
        assert_eq!(format_elapsed(Duration::ZERO), "+ 0.000s");
        assert_eq!(format_elapsed(Duration::from_millis(1234)), "+ 1.234s");
        assert_eq!(format_elapsed(Duration::from_millis(61_500)), "+61.500s");
    }

    #[test]
    fn oldest_entries_are_dropped_at_the_limit() {
        let mut log = EventLog::with_limit(3);
        for (index, text) in ["a", "b", "c", "d"].into_iter().enumerate() {
            log.push_at(LogKind::System, text, Duration::from_millis(index as u64));
        }
        let texts: Vec<_> = log.entries().map(|entry| entry.text.as_str()).collect();
        assert_eq!(texts, ["b", "c", "d"]);
        assert_eq!(log.len(), 3);
        assert_eq!(log.dropped(), 1);
    }

    #[test]
    fn entries_keep_chronological_order() {
        let mut log = EventLog::with_limit(8);
        log.push_at(LogKind::Touch, "first", Duration::from_millis(2));
        log.push_at(LogKind::Press, "second", Duration::from_millis(5));
        let times: Vec<_> = log.entries().map(|entry| entry.at.as_millis()).collect();
        assert_eq!(times, [2, 5]);
        let newest: Vec<_> = log
            .entries()
            .rev()
            .map(|entry| entry.text.as_str())
            .collect();
        assert_eq!(newest, ["second", "first"]);
    }

    #[test]
    fn captured_lines_mirror_event_log_rows() {
        assert_eq!(
            format_record(Duration::from_millis(1234), LogKind::Press, "cancelled"),
            "+ 1.234s PRESS cancelled\n"
        );
        assert_eq!(
            format_record(Duration::ZERO, LogKind::Touch, "contact #1 claimed"),
            "+ 0.000s TOUCH contact #1 claimed\n"
        );
    }

    #[test]
    fn only_lifecycle_timing_restoration_and_panel_actions_pass() {
        // KMS lifecycle, frame timing, restoration and the panel's own actions.
        for (target, level, message) in [
            (
                "gpui_kms::lib",
                ::log::Level::Info,
                "stage=application_entry",
            ),
            (
                "gpui_kms::event_loop",
                ::log::Level::Info,
                "KMS loop wakeups=3 frame_requests=3",
            ),
            (
                "gpui_kms::recovery",
                ::log::Level::Info,
                "stage=console_restored vt=1 display=0 keyboard=1",
            ),
            (
                "gpui_kms::event_loop",
                ::log::Level::Error,
                "KMS session failed: seat lost",
            ),
            ("hello::press", ::log::Level::Info, "cancelled #1"),
            ("hello::tap", ::log::Level::Info, "tap target activated (1)"),
        ] {
            assert!(permits(target, level, message), "{target}: {message}");
        }

        // Raw input device identity, generic debug dumps and non-KMS crates.
        for (target, level, message) in [
            (
                "gpui_kms::input",
                ::log::Level::Info,
                "input device added: Synaptics Touch (event8) keyboard=false touch=true",
            ),
            (
                "gpui_kms::input",
                ::log::Level::Info,
                "input device removed: Synaptics Touch (event8)",
            ),
            (
                "gpui_kms::event_loop",
                ::log::Level::Debug,
                "present_return=1 interval=16ms draw_duration=2ms",
            ),
            ("gpui::keyboard", ::log::Level::Info, "composition updated"),
        ] {
            assert!(!permits(target, level, message), "{target}: {message}");
        }
    }

    #[test]
    fn panel_action_targets_map_back_to_their_log_kind() {
        for kind in [
            LogKind::Touch,
            LogKind::Press,
            LogKind::Tap,
            LogKind::Animation,
            LogKind::System,
        ] {
            assert_eq!(kind_for(action_target(kind), "text"), kind);
        }
        assert_eq!(
            kind_for("gpui_kms::event_loop", "KMS loop wakeups=1"),
            LogKind::Animation
        );
        assert_eq!(
            kind_for("gpui_kms::recovery", "stage=console_saved"),
            LogKind::System
        );
    }
}
