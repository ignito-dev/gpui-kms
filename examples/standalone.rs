//! A fullscreen GPUI application on the gpui-kms backend.
//!
//! This example opens one KMS window, renders a
//! touch-friendly counter and exits through a two-step touch target. It uses
//! only `gpui_kms` (including its GPUI re-export) and the standard library.
//!
//! Set both output variables as described below, then run on the active text VT.
//!
//! ```text
//! cargo run --locked --example standalone
//! ```
//!
//! Inspect the configuration without opening a seat or a display:
//!
//! ```text
//! cargo run --locked --example standalone -- --check
//! ```
//!
//! Output pin (required to render): set both
//! `GPUI_KMS_DEVICE=/dev/dri/cardN` and `GPUI_KMS_CONNECTOR=DP-1`. A missing,
//! partial, noncanonical or malformed pair is refused instead of falling back
//! to scanning. `--check` may run without a pin but still validates one that is
//! present.

use std::{
    cell::Cell,
    env,
    ffi::{OsStr, OsString},
    path::PathBuf,
    process::ExitCode,
    rc::Rc,
};

use gpui_kms::{
    KmsOptions, ModeChoice, ScaleChoice, application,
    gpui::{
        App, Context, DispatchPhase, HitboxBehavior, IntoElement, ParentElement, Pixels, Render,
        Styled, TouchDragEvent, TouchPhase, Window, WindowOptions, canvas, div, prelude::*, px,
        rgb,
    },
};

const DEVICE_ENV: &str = "GPUI_KMS_DEVICE";
const CONNECTOR_ENV: &str = "GPUI_KMS_CONNECTOR";
const DEVICE_PREFIX: &str = "/dev/dri/card";
const OUTPUT_PIN_MARKER: &str = "GPUI_KMS_OUTPUT_PIN_V1";

const BG: u32 = 0x0b1116;
const PANEL: u32 = 0x121b21;
const PANEL_ALT: u32 = 0x0e161b;
const LINE: u32 = 0x24343d;
const TEXT: u32 = 0xe6eef2;
const MUTED: u32 = 0x8aa0ab;
const CYAN: u32 = 0x3fc9d8;
const GREEN: u32 = 0x5ee08a;
const AMBER: u32 = 0xf2b544;
const RED: u32 = 0xf06a6a;

const USAGE: &str = "\
standalone - minimal fullscreen GPUI example for the gpui-kms backend

Usage:
  standalone            open the fullscreen window (both pin variables required)
  standalone --check    validate arguments and an optional output pin; no seat or display
  standalone --help     show this help; no seat or display

Output pin (required to render):
  GPUI_KMS_DEVICE=/dev/dri/cardN and GPUI_KMS_CONNECTOR=DP-1
  Both must be present, canonical, valid UTF-8 and within the u32 range.
  --check accepts no pin, but refuses a partial or malformed pair.

The window is a touch counter with a two-step exit target. It is a KMS
console application, not a desktop window, and it needs an active local
Linux text VT.";

/// The requested action, decided before any hardware is touched.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Run,
    Check,
    Help,
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Action, String> {
    let args: Vec<OsString> = args.into_iter().collect();
    match args.as_slice() {
        [] => Ok(Action::Run),
        [arg] if arg == "--help" || arg == "-h" => Ok(Action::Help),
        [arg] if arg == "--check" => Ok(Action::Check),
        [arg] => Err(format!("unknown argument {:?}\n\n{USAGE}", arg)),
        _ => Err(format!("expected at most one argument\n\n{USAGE}")),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct OutputPin {
    device: PathBuf,
    connector: String,
}

/// Read the optional pin. Both variables are required together and are never
/// treated as a hint when only one is present.
fn output_pin_from_env() -> Result<Option<OutputPin>, String> {
    let device = env::var_os(DEVICE_ENV);
    let connector = env::var_os(CONNECTOR_ENV);
    output_pin(device.as_deref(), connector.as_deref())
}

fn output_pin(
    device: Option<&OsStr>,
    connector: Option<&OsStr>,
) -> Result<Option<OutputPin>, String> {
    match (device, connector) {
        (None, None) => Ok(None),
        (Some(_), None) => Err(format!("{DEVICE_ENV} is set but {CONNECTOR_ENV} is not")),
        (None, Some(_)) => Err(format!("{CONNECTOR_ENV} is set but {DEVICE_ENV} is not")),
        (Some(device), Some(connector)) => Ok(Some(OutputPin {
            device: parse_device(device)?,
            connector: parse_connector(connector)?,
        })),
    }
}

fn parse_device(value: &OsStr) -> Result<PathBuf, String> {
    let text = value
        .to_str()
        .ok_or_else(|| format!("{DEVICE_ENV} is not valid UTF-8"))?;
    let number = text
        .strip_prefix(DEVICE_PREFIX)
        .ok_or_else(|| format!("{DEVICE_ENV} must be {DEVICE_PREFIX}N, got {text:?}"))?;
    let card: u32 = number
        .parse()
        .map_err(|_| format!("{DEVICE_ENV} must end in a card number, got {text:?}"))?;
    if card.to_string() != number {
        return Err(format!(
            "{DEVICE_ENV} must use a canonical card number, got {text:?}"
        ));
    }
    Ok(PathBuf::from(text))
}

fn parse_connector(value: &OsStr) -> Result<String, String> {
    let text = value
        .to_str()
        .ok_or_else(|| format!("{CONNECTOR_ENV} is not valid UTF-8"))?;
    let (name, index) = text.rsplit_once('-').ok_or_else(|| {
        format!("{CONNECTOR_ENV} must be a kernel connector name like DP-1, got {text:?}")
    })?;
    let number: u32 = index
        .parse()
        .map_err(|_| format!("{CONNECTOR_ENV} must end in a connector index, got {text:?}"))?;
    let conventional = number.to_string() == index
        && name
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !text.split('-').any(str::is_empty);
    if !conventional {
        return Err(format!(
            "{CONNECTOR_ENV} is not a conventional kernel connector name, got {text:?}"
        ));
    }
    Ok(text.to_owned())
}

fn options(pin: Option<&OutputPin>) -> KmsOptions {
    let mut options = KmsOptions::default();
    if let Some(pin) = pin {
        options.device = Some(pin.device.clone());
        options.connector = Some(pin.connector.clone());
    }
    options
}

fn pin_summary(pin: Option<&OutputPin>) -> String {
    match pin {
        Some(pin) => format!("{} {}", pin.device.display(), pin.connector),
        None => format!("not configured (set {DEVICE_ENV} and {CONNECTOR_ENV} to open a window)"),
    }
}

fn required_pin(pin: Option<OutputPin>) -> Result<OutputPin, String> {
    pin.ok_or_else(|| {
        format!(
            "{DEVICE_ENV} and {CONNECTOR_ENV} are required to open a KMS window \
             (use --check to validate configuration without them)"
        )
    })
}

fn mode_summary(mode: ModeChoice) -> String {
    match mode {
        ModeChoice::Auto => "auto".to_owned(),
        ModeChoice::Exact { w, h, mhz } => format!("{w}x{h}@{mhz}mHz"),
    }
}

fn scale_summary(scale: ScaleChoice) -> String {
    match scale {
        ScaleChoice::Fixed(value) => format!("{value:.2}"),
        ScaleChoice::FromPhysicalSize { reference_dpi } => {
            format!("from physical size (reference {reference_dpi:.2} DPI)")
        }
    }
}

/// Validate everything that can be validated without a seat. This deliberately
/// does not call `application()`: that opens libseat, DRM and the renderer.
fn check() -> Result<(), String> {
    let pin = output_pin_from_env()?;
    let options = options(pin.as_ref());
    println!("standalone: configuration ok (no seat or display opened)");
    println!("  output:    {}", pin_summary(pin.as_ref()));
    println!("  mode:      {}", mode_summary(options.mode));
    println!("  scale:     {}", scale_summary(options.scale));
    println!("  vt switch: {}", options.vt_switch);
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("standalone: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    match parse_args(env::args_os().skip(1))? {
        Action::Help => {
            println!("{USAGE}");
            Ok(())
        }
        Action::Check => check(),
        Action::Run => launch(),
    }
}

/// Start the real KMS application. Every fallible step happens before or
/// around `Application::run`, and a failed window open quits with a failure
/// status instead of leaving a half-started session.
fn launch() -> Result<(), String> {
    if env::consts::OS != "linux" {
        return Err("gpui-kms requires Linux".to_owned());
    }
    gpui_kms::diagnostics::install_example_logger()
        .map_err(|error| format!("cannot install the standalone log sink: {error}"))?;
    let pin = required_pin(output_pin_from_env()?)?;
    // Refuse remote or headless launches before the seat or DRM is opened.
    gpui_kms::require_local_text_console()
        .map_err(|error| format!("cannot verify the local text console: {error:#}"))?;
    // Report the requested output separately from the driver selection.
    eprintln!(
        "{OUTPUT_PIN_MARKER} device={} connector={}",
        pin.device.display(),
        pin.connector
    );
    let app = application(options(Some(&pin)))
        .map_err(|error| format!("cannot start the KMS platform: {error:#}"))?;
    let failed = Rc::new(Cell::new(false));
    let failure = failed.clone();
    app.run(move |cx| {
        let opened = cx.open_window(WindowOptions::default(), |_, cx| {
            cx.new(|_| Standalone::new())
        });
        let failure = failure.clone();
        cx.spawn(async move |cx| {
            if let Err(error) = opened.await {
                eprintln!("standalone: cannot open the fullscreen window: {error:#}");
                failure.set(true);
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });
    if failed.get() {
        return Err("the fullscreen window could not be opened".to_owned());
    }
    Ok(())
}

/// One logical touch contact, tracked per target. GPUI 0.3.0 does not expose a
/// `TouchId` on `TouchDragEvent`, and its recognizer offers one contact at a
/// time, so a target only needs to remember whether it claimed the current
/// contact and whether that contact has left it.
#[derive(Debug, Default)]
struct Press {
    active: bool,
    cancelled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Touch {
    Started { x: f32, y: f32 },
    Moved { x: f32, y: f32 },
    Ended { x: f32, y: f32 },
    Cancelled,
}

impl Touch {
    fn position(self) -> Option<(f32, f32)> {
        match self {
            Self::Started { x, y } | Self::Moved { x, y } | Self::Ended { x, y } => Some((x, y)),
            Self::Cancelled => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PressResult {
    Ignored,
    /// The `Started` phase landed in this target; the caller must claim it.
    Claimed,
    /// The contact ended inside the target without having been cancelled.
    Activated,
}

impl Press {
    fn handle(&mut self, touch: Touch, target: Rect, hovered: bool) -> PressResult {
        match touch {
            Touch::Started { .. } => {
                if self.active || !hovered {
                    return PressResult::Ignored;
                }
                let inside = touch.position().is_some_and(|(x, y)| target.contains(x, y));
                if !inside {
                    return PressResult::Ignored;
                }
                self.active = true;
                self.cancelled = false;
                PressResult::Claimed
            }
            Touch::Moved { .. } if self.active => {
                if touch
                    .position()
                    .is_some_and(|(x, y)| !target.contains(x, y))
                {
                    self.cancelled = true;
                }
                PressResult::Ignored
            }
            Touch::Ended { .. } if self.active => {
                let inside = touch.position().is_some_and(|(x, y)| target.contains(x, y));
                let activate = inside && !self.cancelled;
                self.active = false;
                self.cancelled = false;
                if activate {
                    PressResult::Activated
                } else {
                    PressResult::Ignored
                }
            }
            Touch::Cancelled if self.active => {
                self.active = false;
                self.cancelled = false;
                PressResult::Ignored
            }
            _ => PressResult::Ignored,
        }
    }
}

/// Rectangle in logical window coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

impl Rect {
    const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn contains(self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }
}

fn target_rect(
    bounds: gpui_kms::gpui::Bounds<Pixels>,
    mask: gpui_kms::gpui::Bounds<Pixels>,
) -> Rect {
    let bounds = bounds.intersect(&mask);
    Rect::new(
        f32::from(bounds.origin.x),
        f32::from(bounds.origin.y),
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
    )
}

fn touch(event: &TouchDragEvent) -> Touch {
    let x = f32::from(event.position.x);
    let y = f32::from(event.position.y);
    match event.phase {
        TouchPhase::Started => Touch::Started {
            x: f32::from(event.start_position.x),
            y: f32::from(event.start_position.y),
        },
        TouchPhase::Moved => Touch::Moved { x, y },
        TouchPhase::Ended => Touch::Ended { x, y },
        TouchPhase::Cancelled => Touch::Cancelled,
    }
}

/// Bounded startup warmup. Mesa may keep the first acquire and present queued
/// until its display event worker starts, so request a few frames to give the
/// worker a chance to run before the first touch. Six requests is enough to
/// cover the three-image warmup path; after that the indicator settles and
/// never requests another frame, whatever input arrives.
const WARMUP_FRAMES: u8 = 6;
const WARMUP_MARK: f32 = 6.0;
const WARMUP_GAP: f32 = 4.0;
const WARMUP_WIDTH: f32 =
    WARMUP_FRAMES as f32 * WARMUP_MARK + (WARMUP_FRAMES - 1) as f32 * WARMUP_GAP;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Warmup {
    requested: u8,
}

impl Warmup {
    fn new() -> Self {
        Self::default()
    }

    fn requested(self) -> u8 {
        self.requested
    }

    fn settled(self) -> bool {
        self.requested >= WARMUP_FRAMES
    }

    /// Claim one frame request. Returns false once the bound is reached, so a
    /// settled startup can never request another frame or restart.
    fn request_next(&mut self) -> bool {
        if self.settled() {
            return false;
        }
        self.requested += 1;
        true
    }
}

struct Standalone {
    count: u64,
    exit_armed: bool,
    counter_press: Press,
    exit_press: Press,
    warmup: Warmup,
}

impl Standalone {
    fn new() -> Self {
        Self {
            count: 0,
            exit_armed: false,
            counter_press: Press::default(),
            exit_press: Press::default(),
            warmup: Warmup::new(),
        }
    }

    fn on_counter(
        &mut self,
        touch: Touch,
        target: Rect,
        hovered: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.counter_press.handle(touch, target, hovered) {
            PressResult::Claimed => true,
            PressResult::Activated => {
                self.count = self.count.saturating_add(1);
                self.exit_armed = false;
                cx.notify();
                false
            }
            PressResult::Ignored => false,
        }
    }

    fn on_exit(
        &mut self,
        touch: Touch,
        target: Rect,
        hovered: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.exit_press.handle(touch, target, hovered) {
            PressResult::Claimed => true,
            PressResult::Activated => {
                if self.exit_armed {
                    cx.quit();
                } else {
                    self.exit_armed = true;
                    cx.notify();
                }
                false
            }
            PressResult::Ignored => false,
        }
    }

    fn header(&self) -> impl IntoElement {
        div()
            .flex()
            .items_baseline()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_3()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(gpui_kms::gpui::FontWeight::BOLD)
                            .text_color(rgb(TEXT))
                            .child("GPUI-KMS"),
                    )
                    .child(
                        div()
                            .text_lg()
                            .text_color(rgb(MUTED))
                            .child("standalone example"),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child("fullscreen · touch · no desktop"),
            )
    }

    /// Six marks while warming up, then READY. The container keeps its exact
    /// width in both states so the footer does not move.
    fn warmup_indicator(&self) -> impl IntoElement {
        let mut indicator = div()
            .w(px(WARMUP_WIDTH))
            .flex()
            .items_center()
            .justify_end()
            .gap_1()
            .text_xs();
        if self.warmup.settled() {
            indicator = indicator.child(div().text_color(rgb(GREEN)).child("READY"));
        } else {
            let done = self.warmup.requested();
            for index in 0..WARMUP_FRAMES {
                indicator = indicator.child(
                    div()
                        .w(px(WARMUP_MARK))
                        .h(px(WARMUP_MARK))
                        .rounded_full()
                        .bg(rgb(if index < done { CYAN } else { LINE })),
                );
            }
        }
        indicator
    }

    fn counter_card(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let count = self.count;
        panel()
            .flex_1()
            .min_h(px(240.))
            .relative()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .border_color(rgb(CYAN))
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui_kms::gpui::FontWeight::BOLD)
                    .text_color(rgb(CYAN))
                    .child("TOUCH COUNTER"),
            )
            .child(
                div()
                    .text_3xl()
                    .font_weight(gpui_kms::gpui::FontWeight::BOLD)
                    .text_color(rgb(TEXT))
                    .child(count.to_string()),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child("tap anywhere in this card"),
            )
            .child(touch_surface(move |touch, target, hovered, cx| {
                entity.update(cx, |this, cx| this.on_counter(touch, target, hovered, cx))
            }))
    }

    fn exit_card(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let armed = self.exit_armed;
        let (color, fill, label, hint) = if armed {
            (
                RED,
                0x2a1215,
                "CONFIRM EXIT",
                "tap again to leave · the console is restored",
            )
        } else {
            (AMBER, PANEL_ALT, "EXIT", "two-step exit · tap once to arm")
        };
        panel()
            .min_h(px(140.))
            .relative()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_1()
            .border_color(rgb(color))
            .bg(rgb(fill))
            .child(
                div()
                    .text_2xl()
                    .font_weight(gpui_kms::gpui::FontWeight::BOLD)
                    .text_color(rgb(color))
                    .child(label),
            )
            .child(div().text_sm().text_color(rgb(MUTED)).child(hint))
            .child(touch_surface(move |touch, target, hovered, cx| {
                entity.update(cx, |this, cx| this.on_exit(touch, target, hovered, cx))
            }))
    }
}

/// A transparent, full-card hitbox. Only `Started` is gated by hover; once a
/// target claims a contact it keeps receiving move/end/cancel phases even when
/// the contact leaves the card.
fn touch_surface(
    handler: impl Fn(Touch, Rect, bool, &mut App) -> bool + 'static,
) -> impl IntoElement {
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |bounds, hitbox, window, _cx| {
            let target = target_rect(bounds, hitbox.content_mask.bounds);
            window.on_mouse_event(move |event: &TouchDragEvent, phase, window, cx: &mut App| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let hovered = event.phase == TouchPhase::Started && hitbox.is_hovered(window);
                if event.phase == TouchPhase::Started && !hovered {
                    return;
                }
                if handler(touch(event), target, hovered, cx) {
                    window.prevent_default();
                }
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

fn panel() -> gpui_kms::gpui::Div {
    div()
        .flex()
        .flex_col()
        .p_5()
        .rounded_xl()
        .border_2()
        .border_color(rgb(LINE))
        .bg(rgb(PANEL))
}

impl Render for Standalone {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.warmup.request_next() {
            window.request_animation_frame();
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_4()
            .p_5()
            .overflow_hidden()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .child(self.header())
            .child(self.counter_card(cx))
            .child(self.exit_card(cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child("output pinned by GPUI_KMS_DEVICE + GPUI_KMS_CONNECTOR"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(self.warmup_indicator())
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(GREEN))
                                    .child("KMS · local display"),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: Rect = Rect::new(10.0, 20.0, 100.0, 50.0);

    #[test]
    fn output_pin_requires_both_environment_values() {
        assert_eq!(output_pin(None, None), Ok(None));
        assert!(output_pin(Some(OsStr::new("/dev/dri/card1")), None).is_err());
        assert!(output_pin(None, Some(OsStr::new("DP-1"))).is_err());
    }

    #[test]
    fn launching_requires_an_output_pin() {
        let error = required_pin(None).unwrap_err();
        assert!(
            error.contains(DEVICE_ENV) && error.contains(CONNECTOR_ENV),
            "{error}"
        );
    }

    #[test]
    fn output_pin_accepts_conventional_values() {
        let pin = output_pin(
            Some(OsStr::new("/dev/dri/card0")),
            Some(OsStr::new("HDMI-A-1")),
        )
        .expect("valid pin");
        assert_eq!(
            pin,
            Some(OutputPin {
                device: PathBuf::from("/dev/dri/card0"),
                connector: "HDMI-A-1".to_owned(),
            })
        );
    }

    #[test]
    fn output_pin_rejects_malformed_values() {
        for device in [
            "",
            "card1",
            "/dev/dri/renderD128",
            "/dev/dri/card",
            "/dev/dri/card01",
            "/dev/dri/card+1",
            "/dev/dri/card1x",
            "/dev/dri/card4294967296",
            "/dev/dri/card999999999999999999999",
        ] {
            assert!(
                output_pin(Some(OsStr::new(device)), Some(OsStr::new("DP-1"))).is_err(),
                "{device:?}"
            );
        }
        for connector in [
            "",
            "DP",
            "DP-",
            "DP--1",
            "DP-01",
            "DP 1",
            "1-1",
            "DP-4294967296",
            "DP-999999999999999999999",
        ] {
            assert!(
                output_pin(
                    Some(OsStr::new("/dev/dri/card1")),
                    Some(OsStr::new(connector))
                )
                .is_err(),
                "{connector:?}"
            );
        }
    }

    #[test]
    fn output_pin_rejects_non_unicode_values() {
        use std::os::unix::ffi::OsStrExt;
        let bad = OsStr::from_bytes(b"/dev/dri/card\xff");
        assert!(output_pin(Some(bad), Some(OsStr::new("DP-1"))).is_err());
        assert!(output_pin(Some(OsStr::new("/dev/dri/card1")), Some(bad)).is_err());
    }

    #[test]
    fn output_pin_accepts_the_u32_maximum() {
        assert_eq!(
            output_pin(
                Some(OsStr::new("/dev/dri/card4294967295")),
                Some(OsStr::new("DP-4294967295"))
            )
            .expect("u32 maximum is canonical"),
            Some(OutputPin {
                device: PathBuf::from("/dev/dri/card4294967295"),
                connector: "DP-4294967295".to_owned(),
            })
        );
    }

    #[test]
    fn summaries_report_the_configured_values() {
        assert_eq!(mode_summary(ModeChoice::Auto), "auto");
        assert_eq!(
            mode_summary(ModeChoice::Exact {
                w: 1920,
                h: 1080,
                mhz: 59940,
            }),
            "1920x1080@59940mHz"
        );
        assert_eq!(scale_summary(ScaleChoice::Fixed(1.5)), "1.50");
        assert_eq!(
            scale_summary(ScaleChoice::FromPhysicalSize {
                reference_dpi: 96.0
            }),
            "from physical size (reference 96.00 DPI)"
        );
    }

    #[test]
    fn output_pin_marker_is_exact() {
        let pin = OutputPin {
            device: PathBuf::from("/dev/dri/card1"),
            connector: "DP-1".to_owned(),
        };
        assert_eq!(
            format!(
                "{OUTPUT_PIN_MARKER} device={} connector={}",
                pin.device.display(),
                pin.connector
            ),
            "GPUI_KMS_OUTPUT_PIN_V1 device=/dev/dri/card1 connector=DP-1"
        );
    }

    #[test]
    fn arguments_select_an_action_before_hardware() {
        assert_eq!(parse_args([]), Ok(Action::Run));
        assert_eq!(parse_args(["--help".into()]), Ok(Action::Help));
        assert_eq!(parse_args(["-h".into()]), Ok(Action::Help));
        assert_eq!(parse_args(["--check".into()]), Ok(Action::Check));
        assert!(parse_args(["--check".into(), "extra".into()]).is_err());
        assert!(parse_args(["unknown".into()]).is_err());
    }

    #[test]
    fn press_claims_only_a_hovered_start_inside_the_target() {
        let mut press = Press::default();
        assert_eq!(
            press.handle(Touch::Started { x: 50.0, y: 30.0 }, TARGET, false),
            PressResult::Ignored
        );
        assert_eq!(
            press.handle(Touch::Started { x: 5.0, y: 5.0 }, TARGET, true),
            PressResult::Ignored
        );
        assert_eq!(
            press.handle(Touch::Started { x: 50.0, y: 30.0 }, TARGET, true),
            PressResult::Claimed
        );
        assert_eq!(
            press.handle(Touch::Ended { x: 50.0, y: 30.0 }, TARGET, false),
            PressResult::Activated
        );
    }

    #[test]
    fn leaving_the_target_cancels_the_press() {
        let mut press = Press::default();
        press.handle(Touch::Started { x: 50.0, y: 30.0 }, TARGET, true);
        press.handle(Touch::Moved { x: 500.0, y: 500.0 }, TARGET, false);
        // Returning inside does not re-arm this contact.
        press.handle(Touch::Moved { x: 50.0, y: 30.0 }, TARGET, false);
        assert_eq!(
            press.handle(Touch::Ended { x: 50.0, y: 30.0 }, TARGET, false),
            PressResult::Ignored
        );
    }

    #[test]
    fn a_second_start_is_ignored_while_a_contact_is_active() {
        let mut press = Press::default();
        press.handle(Touch::Started { x: 50.0, y: 30.0 }, TARGET, true);
        assert_eq!(
            press.handle(Touch::Started { x: 60.0, y: 30.0 }, TARGET, true),
            PressResult::Ignored
        );
        assert_eq!(
            press.handle(Touch::Ended { x: 50.0, y: 30.0 }, TARGET, false),
            PressResult::Activated
        );
    }

    #[test]
    fn platform_cancel_ends_the_contact_without_activation() {
        let mut press = Press::default();
        press.handle(Touch::Started { x: 50.0, y: 30.0 }, TARGET, true);
        assert_eq!(
            press.handle(Touch::Cancelled, TARGET, false),
            PressResult::Ignored
        );
        assert_eq!(
            press.handle(Touch::Ended { x: 50.0, y: 30.0 }, TARGET, false),
            PressResult::Ignored
        );
    }

    #[test]
    fn warmup_requests_six_frames_then_settles_permanently() {
        let mut warmup = Warmup::new();
        for expected in 1..=WARMUP_FRAMES {
            assert!(warmup.request_next(), "frame {expected}");
            assert_eq!(warmup.requested(), expected);
            assert_eq!(warmup.settled(), expected == WARMUP_FRAMES);
        }
        for _ in 0..3 {
            assert!(!warmup.request_next());
        }
        assert_eq!(warmup.requested(), WARMUP_FRAMES);
        assert!(warmup.settled());
    }

    #[test]
    fn warmup_never_restarts_from_button_activity() {
        let mut warmup = Warmup::new();
        while warmup.request_next() {}

        // A full press cycle while settled still activates normally.
        let mut press = Press::default();
        assert_eq!(
            press.handle(Touch::Started { x: 50.0, y: 30.0 }, TARGET, true),
            PressResult::Claimed
        );
        assert_eq!(
            press.handle(Touch::Ended { x: 50.0, y: 30.0 }, TARGET, false),
            PressResult::Activated
        );

        assert!(warmup.settled());
        assert_eq!(warmup.requested(), WARMUP_FRAMES);
        assert!(!warmup.request_next());
    }

    #[test]
    fn warmup_shows_progress_without_changing_press_semantics() {
        let mut warmup = Warmup::new();
        assert!(warmup.request_next());
        assert!(warmup.request_next());
        assert_eq!(warmup.requested(), 2);
        assert!(!warmup.settled());

        // Early input is handled by the same contact state machine.
        let mut press = Press::default();
        press.handle(Touch::Started { x: 50.0, y: 30.0 }, TARGET, true);
        press.handle(Touch::Moved { x: 500.0, y: 500.0 }, TARGET, false);
        assert_eq!(
            press.handle(Touch::Ended { x: 50.0, y: 30.0 }, TARGET, false),
            PressResult::Ignored
        );

        // Contact activity neither consumes nor restarts warmup frames.
        assert_eq!(warmup.requested(), 2);
        assert!(warmup.request_next());
        assert_eq!(warmup.requested(), 3);
    }

    #[test]
    fn rect_edges_are_half_open() {
        assert!(TARGET.contains(10.0, 20.0));
        assert!(TARGET.contains(109.9, 69.9));
        assert!(!TARGET.contains(110.0, 30.0));
        assert!(!TARGET.contains(20.0, 70.0));
    }
}
