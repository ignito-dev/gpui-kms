//! Explore touch handling, scrolling and animation on a fullscreen KMS panel.
//!
//! Set `GPUI_KMS_DEVICE` and `GPUI_KMS_CONNECTOR` on the active text VT, then run
//! `cargo run --locked --example hello`
//!
//! The panel has no connection to machinery. It includes a press-and-hold target
//! that claims `TouchDragEvent::Started`, an ordinary tap target, a scroll
//! area, a stoppable animation that starts idle, and an event log with
//! relative timestamps.
//!
//! Exit is a two-step, visible control. Startup failure returns a nonzero exit
//! code: `application()` errors are returned, and a failed `open_window` task
//! sets a flag, quits the loop and is reported after `run` returns.

#[path = "hello/log.rs"]
mod log;
#[path = "hello/press.rs"]
mod press;

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    ffi::OsStr,
    path::PathBuf,
    process::ExitCode,
    rc::Rc,
    time::Instant,
};

use gpui::{
    App, Context, DispatchPhase, FontWeight, HitboxBehavior, IntoElement, ParentElement, Pixels,
    Render, SharedString, Styled, TouchDragEvent, TouchPhase, Window, WindowOptions, canvas, div,
    prelude::*, px, relative, rgb,
};
use gpui_kms::{KmsOptions, application, hold::HoldEvent};
use log::{EventLog, LogKind, format_elapsed};
use press::{PressAdapter, PressOutcome, Rect, TouchSample};

// Palette: dark industrial panel with high-contrast status colours.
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
const VIOLET: u32 = 0x9d8cff;

/// Opt-in output pin. Both variables must be set together and valid; a
/// partial or malformed pair is an error, never a fallback to scanning.
const DEVICE_ENV: &str = "GPUI_KMS_DEVICE";
const CONNECTOR_ENV: &str = "GPUI_KMS_CONNECTOR";
const DEVICE_PREFIX: &str = "/dev/dri/card";
const OUTPUT_PIN_MARKER: &str = "GPUI_KMS_OUTPUT_PIN_V1";

#[derive(Debug, PartialEq, Eq)]
struct OutputPin {
    device: PathBuf,
    connector: String,
}

#[derive(Debug, PartialEq, Eq)]
enum OutputSelection {
    Default,
    Pinned(OutputPin),
}

impl OutputSelection {
    fn into_options(self) -> KmsOptions {
        let mut options = KmsOptions::default();
        if let Self::Pinned(pin) = self {
            options.device = Some(pin.device);
            options.connector = Some(pin.connector);
        }
        options
    }
}

impl OutputPin {
    fn parse(device: &OsStr, connector: &OsStr) -> anyhow::Result<Self> {
        let device = device
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("{DEVICE_ENV} is not valid UTF-8"))?;
        let connector = connector
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("{CONNECTOR_ENV} is not valid UTF-8"))?;
        Ok(Self {
            device: parse_device(device)?,
            connector: parse_connector(connector)?,
        })
    }
}

fn output_selection_from_env() -> anyhow::Result<OutputSelection> {
    let device = std::env::var_os(DEVICE_ENV);
    let connector = std::env::var_os(CONNECTOR_ENV);
    output_selection(device.as_deref(), connector.as_deref())
}

fn output_selection(
    device: Option<&OsStr>,
    connector: Option<&OsStr>,
) -> anyhow::Result<OutputSelection> {
    match (device, connector) {
        (None, None) => Ok(OutputSelection::Default),
        (Some(_), None) => anyhow::bail!("{DEVICE_ENV} is set but {CONNECTOR_ENV} is not"),
        (None, Some(_)) => anyhow::bail!("{CONNECTOR_ENV} is set but {DEVICE_ENV} is not"),
        (Some(device), Some(connector)) => Ok(OutputSelection::Pinned(OutputPin::parse(
            device, connector,
        )?)),
    }
}

fn parse_device(value: &str) -> anyhow::Result<PathBuf> {
    let number = value
        .strip_prefix(DEVICE_PREFIX)
        .ok_or_else(|| anyhow::anyhow!("{DEVICE_ENV} must be {DEVICE_PREFIX}N, got {value:?}"))?;
    let card: u32 = number
        .parse()
        .map_err(|_| anyhow::anyhow!("{DEVICE_ENV} must end in a card number, got {value:?}"))?;
    if card.to_string() != number {
        anyhow::bail!("{DEVICE_ENV} must use a canonical card number, got {value:?}");
    }
    Ok(PathBuf::from(value))
}

fn parse_connector(value: &str) -> anyhow::Result<String> {
    let (name, index) = value.rsplit_once('-').ok_or_else(|| {
        anyhow::anyhow!("{CONNECTOR_ENV} must be a kernel connector name like DP-1, got {value:?}")
    })?;
    let number: u32 = index.parse().map_err(|_| {
        anyhow::anyhow!("{CONNECTOR_ENV} must end in a connector index, got {value:?}")
    })?;
    if number.to_string() != index {
        anyhow::bail!("{CONNECTOR_ENV} must use a canonical connector index, got {value:?}");
    }
    let conventional = name
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !value.split('-').any(str::is_empty);
    if !conventional {
        anyhow::bail!("{CONNECTOR_ENV} is not a conventional kernel connector name, got {value:?}");
    }
    Ok(value.to_owned())
}

fn output_pin_line(pin: &OutputPin) -> String {
    format!(
        "{OUTPUT_PIN_MARKER} device={} connector={}",
        pin.device.display(),
        pin.connector
    )
}

const SCROLL_ROWS: [(&str, &str); 24] = [
    ("Contact lifetime", "one contact id from start to end"),
    ("Started inside", "claimed with prevent_default"),
    ("Started outside", "never claimed by the press target"),
    ("Release inside", "one activation, count increases once"),
    ("Slide out while held", "press clears and shows cancelled"),
    ("Slide back in", "stays cancelled, does not re-arm"),
    ("Lift after cancel", "no activation is recorded"),
    ("Duplicate end", "ignored by the press machine"),
    ("Second contact", "cannot complete the first press"),
    ("Fresh contact", "new id after lift or platform cancel"),
    ("Platform cancel", "press clears exactly once"),
    ("Movement after cancel", "ignored until a new contact"),
    ("Tap target", "ordinary tap activates on lift"),
    ("Pan this list", "must not reach the press target"),
    ("Scroll momentum", "must not activate the press target"),
    ("Stationary hold", "no movement events required"),
    ("Release before claim", "cannot activate the target"),
    ("Exit armed", "second tap confirms, cancel disarms"),
    ("Animation idle", "no frames are requested"),
    ("Animation running", "frames are requested each tick"),
    ("Animation stopped", "one final frame, then idle"),
    ("Seat loss", "contacts cancel, press clears once"),
    ("Display loss", "no stale activation is kept"),
    ("Instrumentation", "timings exclude physical scanout"),
];

struct Hello {
    press: PressAdapter,
    tap_count: u32,
    contacts: u32,
    log: EventLog,
    animation: AnimationState,
    exit_armed: bool,
    boot_logged: bool,
    renders: u64,
    /// Opt-in stationary touch cancellation diagnostic, from
    /// `GPUI_KMS_VERIFY_HOLD=1`.
    verify_hold: bool,
    hold: HoldEvidence,
    /// Backend hold events, consumed at the start of the next touch sample or
    /// render so their order relative to widget phases is preserved.
    hold_events: Rc<RefCell<VecDeque<HoldEvent>>>,
    /// Coalesces event-driven redraw requests from the backend callback.
    hold_notify_pending: Rc<Cell<bool>>,
    hold_observer_installed: bool,
}

/// Evidence stages for the opt-in hold diagnostic.
///
/// A pass needs all four correlated steps: a backend-confirmed timer injection
/// of the claimed contact, the widget's terminal cancel for that contact, the
/// original physical up (which GPUI never receives), and finally one fresh
/// claimed tap with exactly one activation. Elapsed time, a second contact, a
/// slide-out, a normal release or an unrelated device/seat cancel cannot
/// substitute for any step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HoldStage {
    #[default]
    Waiting,
    /// A contact was claimed while the backend had a hold armed.
    Holding,
    /// The backend confirmed the timer cancelled exactly that contact.
    Injected,
    /// The widget saw the terminal cancel; waiting for the physical up.
    AwaitingLift,
    /// The physical up arrived; the next claimed tap may recover.
    Ready,
    /// A genuinely fresh contact after the lift is being checked.
    Recovering,
    Recovered,
}

#[derive(Debug)]
struct HoldRound {
    hold: u64,
    cancelled_id: Option<u64>,
    baseline_activations: u32,
    injected: bool,
    lifted: bool,
}

#[derive(Debug, Default)]
struct HoldEvidence {
    stage: HoldStage,
    /// The widget contact currently owned by this round.
    contact: Option<u64>,
    /// A backend hold that armed but has not been claimed yet.
    armed: Option<u64>,
    round: Option<HoldRound>,
    /// A contact claimed after the timer cancel but before the physical up.
    early: Option<u64>,
}

impl HoldEvidence {
    fn pressed(&mut self, id: u64) {
        match self.stage {
            HoldStage::Ready => {
                let round = self.round.as_ref();
                if round.is_some_and(|round| {
                    round.lifted
                        && round.cancelled_id.is_some_and(|old| id > old)
                        && self.early.is_none()
                }) {
                    self.contact = Some(id);
                    self.stage = HoldStage::Recovering;
                } else {
                    self.stage = HoldStage::Waiting;
                }
            }
            HoldStage::Waiting => {
                self.contact = Some(id);
                if let Some(hold) = self.armed.take() {
                    self.round = Some(HoldRound {
                        hold,
                        cancelled_id: None,
                        baseline_activations: 0,
                        injected: false,
                        lifted: false,
                    });
                    self.stage = HoldStage::Holding;
                }
            }
            // A new claim before the original physical up is never recovery.
            HoldStage::Injected | HoldStage::AwaitingLift => {
                self.early = Some(id);
            }
            _ => {}
        }
    }

    /// An unclaimed sample arrived before the armed hold was claimed. The
    /// backend may still inject the timer, but it cannot be this widget's
    /// contact, so never attach it to a later tap.
    fn no_claim(&mut self) {
        if self.stage == HoldStage::Waiting {
            self.armed = None;
        }
    }

    /// One event from the KMS backend, in emission order.
    fn backend(&mut self, event: HoldEvent, cancels: u32) -> Option<String> {
        match event {
            HoldEvent::Armed { hold } => {
                if self.stage == HoldStage::Recovered {
                    self.stage = HoldStage::Waiting;
                    self.round = None;
                    self.early = None;
                }
                if self.round.is_none() && self.stage == HoldStage::Waiting {
                    if self.contact.is_some() {
                        // The claim handshake delivers Armed after Started.
                        self.armed = None;
                        self.round = Some(HoldRound {
                            hold,
                            cancelled_id: None,
                            baseline_activations: 0,
                            injected: false,
                            lifted: false,
                        });
                        self.stage = HoldStage::Holding;
                    } else {
                        self.armed = Some(hold);
                    }
                }
                None
            }
            HoldEvent::Disarmed { hold } => {
                if self.armed == Some(hold) {
                    self.armed = None;
                }
                if self.round.as_ref().is_some_and(|round| round.hold == hold)
                    && !self.round.as_ref().is_some_and(|round| round.injected)
                {
                    self.round = None;
                    self.stage = HoldStage::Waiting;
                }
                None
            }
            HoldEvent::Injected { hold } => {
                if self.armed == Some(hold) {
                    self.armed = None;
                }
                let matched = self.round.as_mut().is_some_and(|round| {
                    round.hold == hold && !round.injected && self.contact.is_some()
                });
                if matched {
                    if let Some(round) = self.round.as_mut() {
                        round.injected = true;
                    }
                    self.stage = HoldStage::Injected;
                    Some(format!(
                        "GPUI_KMS_HOLD_TIMER hold={hold} action=injected cancels={cancels}"
                    ))
                } else {
                    None
                }
            }
            HoldEvent::Missed { hold } => {
                if self.armed == Some(hold) {
                    self.armed = None;
                }
                if self.round.as_ref().is_some_and(|round| round.hold == hold) {
                    self.round = None;
                    self.stage = HoldStage::Waiting;
                    Some(format!("GPUI_KMS_HOLD_ABORT hold={hold} reason=missed"))
                } else {
                    None
                }
            }
            HoldEvent::Lifted { hold } => {
                let matched = self
                    .round
                    .as_ref()
                    .is_some_and(|round| round.hold == hold && round.injected);
                if !matched {
                    return None;
                }
                if let Some(round) = self.round.as_mut() {
                    round.lifted = true;
                }
                if self.early.is_some() {
                    // A contact was claimed before the lift. It cannot recover,
                    // and this round is spent even though the lift is real.
                    self.stage = HoldStage::Waiting;
                    self.round = None;
                } else {
                    self.stage = HoldStage::Ready;
                }
                Some(format!("GPUI_KMS_HOLD_LIFT hold={hold}"))
            }
            HoldEvent::Aborted { hold } => {
                if self.armed == Some(hold) {
                    self.armed = None;
                }
                if self.round.as_ref().is_some_and(|round| round.hold == hold) {
                    self.round = None;
                    self.stage = HoldStage::Waiting;
                    Some(format!("GPUI_KMS_HOLD_ABORT hold={hold} reason=lost"))
                } else {
                    None
                }
            }
        }
    }

    /// A terminal `TouchPhase::Cancelled` from the platform. Only the cancel of
    /// the claimed contact in a backend-confirmed round is evidence.
    fn platform_cancel(&mut self, id: u64, cancels: u32, activations: u32) -> Option<String> {
        if self.contact != Some(id) {
            return None;
        }
        self.contact = None;
        let round = self.round.as_mut()?;
        match self.stage {
            HoldStage::Injected if round.injected && round.cancelled_id.is_none() => {
                round.cancelled_id = Some(id);
                round.baseline_activations = activations;
                self.stage = HoldStage::AwaitingLift;
                Some(format!(
                    "GPUI_KMS_HOLD_CANCELLED hold={} cancels={cancels}",
                    round.hold
                ))
            }
            HoldStage::Holding => {
                // A normal, seat-loss or device-loss cancel before the timer
                // confirmed injection is terminal but not hold evidence.
                self.round = None;
                self.stage = HoldStage::Waiting;
                None
            }
            _ => None,
        }
    }

    /// A contact ended without a platform cancel (early lift, slide-out).
    fn contact_ended(&mut self, id: Option<u64>) {
        if self.contact == id {
            self.contact = None;
        }
        if self.early == id {
            self.early = None;
        }
        match self.stage {
            HoldStage::Holding => {
                self.round = None;
                self.stage = HoldStage::Waiting;
            }
            // A recovery attempt that did not activate keeps the lift valid
            // for another genuinely fresh tap.
            HoldStage::Recovering => self.stage = HoldStage::Ready,
            _ => {}
        }
    }

    /// A normal in-target release. Only a fresh contact after the physical up
    /// can recover, and only with exactly one new activation.
    fn activated(&mut self, activations: u32) -> Option<String> {
        let id = self.contact.take()?;
        let HoldStage::Recovering = self.stage else {
            return None;
        };
        let round = self.round.as_ref()?;
        let valid = round.lifted
            && self.early.is_none()
            && round.cancelled_id.is_some_and(|old| id > old)
            && activations == round.baseline_activations.saturating_add(1);
        if valid {
            let hold = round.hold;
            self.stage = HoldStage::Recovered;
            Some(format!(
                "GPUI_KMS_HOLD_RECOVERED hold={hold} activations={activations} delta=1"
            ))
        } else {
            self.round = None;
            self.stage = HoldStage::Waiting;
            None
        }
    }
}

impl Hello {
    fn new() -> Self {
        Self::with_verify_hold(std::env::var("GPUI_KMS_VERIFY_HOLD").as_deref() == Ok("1"))
    }

    fn with_verify_hold(verify_hold: bool) -> Self {
        Self {
            press: PressAdapter::new(Rect::new(0., 0., 0., 0.)),
            tap_count: 0,
            contacts: 0,
            log: EventLog::new(),
            animation: AnimationState::default(),
            exit_armed: false,
            boot_logged: false,
            renders: 0,
            verify_hold,
            hold: HoldEvidence::default(),
            hold_events: Rc::new(RefCell::new(VecDeque::new())),
            hold_notify_pending: Rc::new(Cell::new(false)),
            hold_observer_installed: false,
        }
    }

    /// Install the backend evidence callback once, on the first render where a
    /// GPUI context exists. The callback wakes the panel without waiting for
    /// the next widget event, so a suppressed physical up still updates it.
    fn install_hold_observer(&mut self, cx: &mut Context<Self>) {
        self.hold_observer_installed = true;
        let sink = self.hold_events.clone();
        let pending = self.hold_notify_pending.clone();
        let entity = cx.weak_entity();
        let app = cx.to_async();
        gpui_kms::hold::observe(move |event| {
            sink.borrow_mut().push_back(event);
            if pending.replace(true) {
                return;
            }
            let entity = entity.clone();
            let pending = pending.clone();
            app.spawn(async move |cx| {
                cx.update(|app| {
                    if entity
                        .update(app, |this, cx| {
                            pending.set(false);
                            this.drain_hold_events();
                            cx.notify();
                        })
                        .is_err()
                    {
                        pending.set(false);
                    }
                });
            })
            .detach();
        });
    }

    /// Consume backend evidence before the widget phase that follows it.
    /// Nothing is logged here unless the round really reached that step.
    fn drain_hold_events(&mut self) {
        let events: Vec<_> = self.hold_events.borrow_mut().drain(..).collect();
        for event in events {
            let cancels = self.press.machine().cancellations();
            if let Some(line) = self.hold.backend(event, cancels) {
                self.log.push_action(LogKind::Press, line);
            }
        }
    }

    /// Feed one touch-drag phase into the press adapter. Returns true when the
    /// caller must claim the event with `Window::prevent_default()`.
    fn on_touch_sample(
        &mut self,
        sample: TouchSample,
        bounds: Rect,
        cx: &mut Context<Self>,
    ) -> bool {
        self.press.set_bounds(bounds);
        self.drain_hold_events();
        let before_id = self.press.machine().active_id();
        let result = self.press.handle(sample);
        if result.claimed && self.verify_hold {
            // Explicit handshake: only a contact the press target claimed may
            // become a hold. Device and slot stay in the backend.
            gpui_kms::hold::claim();
        }
        if !result.claimed {
            self.hold.no_claim();
        }
        match result.outcome {
            PressOutcome::Pressed => {
                self.contacts = self.contacts.saturating_add(1);
                let id = self.press.machine().active_id().unwrap_or(0);
                self.log.push_action(
                    LogKind::Touch,
                    format!("contact #{id} claimed TouchDrag::Started"),
                );
                if self.verify_hold {
                    self.hold.pressed(id);
                }
            }
            PressOutcome::Cancelled => {
                let cancels = self.press.machine().cancellations();
                let activations = self.press.machine().activations();
                let text = match sample {
                    // The contact is still down, just outside the target.
                    TouchSample::Moved { .. } => {
                        format!("left target · press cleared, waiting for lift · cancels {cancels}")
                    }
                    // Lifted outside without a prior move: one cancel, no
                    // activation.
                    TouchSample::Ended { .. } => {
                        format!("released outside · cancelled, no activation · cancels {cancels}")
                    }
                    // The platform cancelled the contact. This is terminal even
                    // when the press had already been cancelled by sliding out.
                    TouchSample::Cancelled { .. } => {
                        format!("platform cancel · contact ended · cancels {cancels}")
                    }
                    TouchSample::Started { .. } => {
                        format!("cancelled · press cleared · cancels {cancels}")
                    }
                };
                self.log.push_action(LogKind::Press, text);
                if self.verify_hold {
                    match sample {
                        TouchSample::Cancelled { .. } => {
                            if let Some(id) = before_id
                                && let Some(line) =
                                    self.hold.platform_cancel(id, cancels, activations)
                            {
                                self.log.push_action(LogKind::Press, line);
                            }
                        }
                        // Sliding out or lifting ends this round's claim even
                        // though the press machine waits for the contact end.
                        TouchSample::Moved { .. } | TouchSample::Ended { .. } => {
                            self.hold.contact_ended(before_id);
                        }
                        _ => {}
                    }
                }
            }
            PressOutcome::Activated => {
                let count = self.press.machine().activations();
                self.log.push_action(
                    LogKind::Press,
                    format!("released inside · activation #{count}"),
                );
                if self.verify_hold
                    && let Some(line) = self.hold.activated(count)
                {
                    self.log.push_action(LogKind::Press, line);
                }
            }
            PressOutcome::ReleasedAfterCancel => {
                let cancels = self.press.machine().cancellations();
                self.log.push_action(
                    LogKind::Press,
                    format!("released after cancel · no activation · cancels {cancels}"),
                );
                if self.verify_hold {
                    self.hold.contact_ended(before_id);
                }
            }
            PressOutcome::Ignored => return false,
        }
        cx.notify();
        result.claimed
    }

    fn toggle_animation(&mut self) {
        if self.animation.running {
            self.animation.stop();
            self.log
                .push_action(LogKind::Animation, "animation stopped");
        } else {
            self.animation.start();
            self.log
                .push_action(LogKind::Animation, "animation started");
        }
    }

    fn header(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let exit_armed = self.exit_armed;
        let exit = if exit_armed {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    action("CONFIRM EXIT", RED, 0x2a1215)
                        .id("exit-confirm")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.log.push_action(LogKind::System, "exit confirmed");
                            cx.quit();
                        })),
                )
                .child(
                    action("CANCEL", MUTED, PANEL_ALT)
                        .id("exit-cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.exit_armed = false;
                            this.log.push_action(LogKind::System, "exit cancelled");
                            cx.notify();
                        })),
                )
        } else {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    action("EXIT PANEL", CYAN, PANEL_ALT)
                        .id("exit-arm")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.exit_armed = true;
                            this.log
                                .push_action(LogKind::System, "exit armed · tap confirm");
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(MUTED))
                        .child("tap twice to return to the console"),
                )
        };

        div()
            .flex()
            .items_center()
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
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(TEXT))
                            .child("GPUI-KMS"),
                    )
                    .child(
                        div()
                            .text_lg()
                            .text_color(rgb(MUTED))
                            .child("touch diagnostics · hello"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(tag("PANEL ONLY", CYAN))
                    .child(tag("NO MACHINE LINK", MUTED))
                    .child(exit),
            )
    }

    fn body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let scale = window.scale_factor();
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .gap_3()
            .child(self.left_column(
                f32::from(viewport.width),
                f32::from(viewport.height),
                scale,
                cx,
            ))
            .child(self.right_column(cx))
    }

    fn left_column(
        &mut self,
        viewport_width: f32,
        viewport_height: f32,
        scale: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("hello-left-column")
            .flex_1()
            .min_w(px(400.))
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            // Fallback for short viewports: the controls column scrolls
            // rather than clipping. It is not scrollable at 1920x1080, and it
            // contains no nested scroll area.
            .overflow_hidden()
            .overflow_y_scroll()
            .child(self.guidance_card())
            .child(self.press_card(cx))
            .child(self.tap_card(cx))
            .child(self.instrumentation_card(viewport_width, viewport_height, scale))
    }

    fn right_column(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex_1()
            .min_w(px(400.))
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.animation_card(cx))
            .child(self.scroll_card())
            .child(self.log_card())
    }

    fn guidance_card(&self) -> impl IntoElement {
        if self.verify_hold {
            let (status, color) = self.hold_status();
            return panel()
                .child(section_title(
                    "OPERATOR CHECK",
                    "held touch cancellation",
                ))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(step(
                            "1",
                            "Hold PRESS & HOLD still. The platform cancels it after ~2 s, before you lift.",
                        ))
                        .child(step(
                            "2",
                            "Lift the same contact. The panel logs GPUI_KMS_HOLD_LIFT; GPUI never sees that stale up.",
                        ))
                        .child(step(
                            "3",
                            "Only after LIFT, tap PRESS & HOLD once. Exactly one activation logs recovery.",
                        ))
                        .child(step(
                            "4",
                            "Event log order: HOLD_TIMER, HOLD_CANCELLED, HOLD_LIFT, HOLD_RECOVERED.",
                        )),
                )
                .child(tag(status, color));
        }
        panel()
            .child(section_title("OPERATOR CHECK", "touch interactions"))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(step(
                        "1",
                        "Hold the large target. It turns green before you lift.",
                    ))
                    .child(step(
                        "2",
                        "Slide out while holding. It turns red and stays cancelled.",
                    ))
                    .child(step(
                        "3",
                        "Lift. A second finger during a hold must not finish the first.",
                    ))
                    .child(step(
                        "4",
                        "Tap the small target once. Panning the list must not activate it.",
                    )),
            )
    }

    fn hold_status(&self) -> (&'static str, u32) {
        match self.hold.stage {
            HoldStage::Waiting => ("WAITING FOR HOLD", MUTED),
            HoldStage::Holding => ("HOLDING · STILL", AMBER),
            HoldStage::Injected => ("TIMER CANCELLED", RED),
            HoldStage::AwaitingLift => ("LIFT THE OLD CONTACT", RED),
            HoldStage::Ready => ("LIFTED · TAP ONCE", CYAN),
            HoldStage::Recovering => ("FRESH CONTACT", CYAN),
            HoldStage::Recovered => ("RECOVERED", GREEN),
        }
    }

    fn press_card(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let machine = self.press.machine();
        let held = machine.is_held();
        let cancelled = machine.is_cancelled_awaiting_lift();
        let activations = machine.activations();
        let cancellations = machine.cancellations();
        let active_id = machine.active_id();
        let contact = if machine.is_active() {
            active_id.map_or_else(|| "contact".to_string(), |id| format!("contact #{id}"))
        } else {
            "no contact".to_string()
        };
        let last = machine.last_outcome();

        let (state, color) = if held {
            ("HELD", GREEN)
        } else if cancelled {
            ("CANCELLED", RED)
        } else {
            ("IDLE", MUTED)
        };
        let last_color = match last {
            Some(PressOutcome::Activated) => GREEN,
            Some(PressOutcome::Cancelled | PressOutcome::ReleasedAfterCancel) => RED,
            Some(PressOutcome::Pressed) => AMBER,
            _ => MUTED,
        };

        panel()
            .flex_1()
            .min_h(px(220.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(section_title(
                        "PRESS & HOLD",
                        "claims touch drag in its bounds",
                    ))
                    .child(tag(state, color)),
            )
            .child(self.press_target(held, cancelled, activations, color, cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(tag(
                                format!("LAST: {}", last.map_or("none", PressOutcome::label)),
                                last_color,
                            ))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .child(format!("{contact} · cancels {cancellations}")),
                            ),
                    )
                    .child(
                        action("RESET COUNTS", MUTED, PANEL_ALT)
                            .id("press-reset")
                            .h(px(34.))
                            .px_3()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.press.reset_counts();
                                this.log.push_action(LogKind::Press, "counts reset");
                                cx.notify();
                            })),
                    ),
            )
    }

    fn press_target(
        &mut self,
        held: bool,
        cancelled: bool,
        activations: u32,
        color: u32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (label, hint, fill) = if held {
            (
                "HELD",
                "Release inside to activate · slide outside to cancel",
                0x11301f,
            )
        } else if cancelled {
            ("CANCELLED", "No activation · lift to rearm", 0x301417)
        } else {
            (
                "PRESS & HOLD",
                "TouchDrag::Started is claimed here · release inside to activate",
                0x0d2127,
            )
        };
        let hint = if self.verify_hold {
            match self.hold.stage {
                HoldStage::Waiting => "Opt-in hold test · GPUI_KMS_VERIFY_HOLD=1",
                HoldStage::Holding => "Hold still · platform cancel in ~2 s",
                HoldStage::Injected => "Timer cancelled this contact · lift it",
                HoldStage::AwaitingLift => "Waiting for the original physical lift",
                HoldStage::Ready => "Lift seen · tap once inside",
                HoldStage::Recovering => "Fresh contact · release inside once",
                HoldStage::Recovered => "Recovered · no phantom activation",
            }
        } else {
            hint
        };

        let entity = cx.entity();
        div()
            .relative()
            .flex_1()
            .min_h(px(150.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .rounded_xl()
            .border_3()
            .border_color(rgb(color))
            .bg(rgb(fill))
            .text_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(82.))
                    .rounded_full()
                    .border_4()
                    .border_color(rgb(color))
                    .child(div().size(px(34.)).rounded_full().bg(rgb(color))),
            )
            .child(
                div()
                    .text_3xl()
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(TEXT))
                    .child(label),
            )
            .child(div().text_sm().text_color(rgb(MUTED)).child(hint))
            .child(tag(format!("ACTIVATIONS {activations:02}"), color))
            .child(
                canvas(
                    |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
                    move |bounds, hitbox, window, _cx| {
                        // `TouchDragEvent` carries no `TouchId` in GPUI 0.3.0,
                        // so the adapter numbers contacts when it claims
                        // `Started`. GPUI's recognizer enforces one contact at
                        // a time. The target is the visible part of the canvas:
                        // its bounds intersected with the hitbox content mask,
                        // so clipped or scrolled-away area is never "inside".
                        let target = target_rect(bounds, hitbox.content_mask.bounds);
                        window.on_mouse_event(
                            move |event: &TouchDragEvent, phase, window, cx: &mut App| {
                                if phase != DispatchPhase::Bubble {
                                    return;
                                }
                                // Only a fresh contact must land on the hovered
                                // (unclipped, topmost) hitbox. Once claimed,
                                // later phases are delivered even outside it.
                                let hovered =
                                    event.phase == TouchPhase::Started && hitbox.is_hovered(window);
                                if !deliver_phase(event.phase, hovered) {
                                    return;
                                }
                                let sample = touch_sample(event);
                                let claimed = entity.update(cx, |this, cx| {
                                    this.on_touch_sample(sample, target, cx)
                                });
                                if claimed {
                                    window.prevent_default();
                                }
                            },
                        );
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
    }

    fn tap_card(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.tap_count;
        panel()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(section_title(
                        "ORDINARY TAP TARGET",
                        "synthesized mouse click on lift",
                    ))
                    .child(tag(format!("TAPS {count:02}"), GREEN)),
            )
            .child(
                div()
                    .id("hello-tap-target")
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(px(54.))
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(GREEN))
                    .bg(rgb(0x0f2a1b))
                    .text_lg()
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(GREEN))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(GREEN)).text_color(rgb(BG)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tap_count = this.tap_count.saturating_add(1);
                        this.log.push_action(
                            LogKind::Tap,
                            format!("tap target activated ({})", this.tap_count),
                        );
                        cx.notify();
                    }))
                    .child("TAP TARGET"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child("A tap activates on lift. Panning or momentum in the list must not."),
            )
    }

    fn instrumentation_card(
        &self,
        viewport_width: f32,
        viewport_height: f32,
        scale: f32,
    ) -> impl IntoElement {
        let machine = self.press.machine();
        panel()
            .child(section_title("INSTRUMENTATION", "real values only"))
            .child(
                div()
                    .flex()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(metric(
                                "VIEWPORT",
                                format!("{viewport_width:.0} × {viewport_height:.0} px"),
                                Some("logical"),
                                true,
                            ))
                            .child(metric(
                                "SCALE FACTOR",
                                format!("{scale:.2} ×"),
                                Some("platform mapping"),
                                true,
                            ))
                            .child(metric(
                                "CONTACTS CLAIMED",
                                self.contacts.to_string(),
                                None,
                                true,
                            ))
                            .child(metric(
                                "PRESS ACTIVATIONS",
                                machine.activations().to_string(),
                                None,
                                true,
                            )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(metric(
                                "CANCEL EPISODES",
                                machine.cancellations().to_string(),
                                None,
                                true,
                            ))
                            .child(metric(
                                "TAP ACTIVATIONS",
                                self.tap_count.to_string(),
                                None,
                                true,
                            ))
                            .child(metric(
                                "RENDER PASSES",
                                self.renders.to_string(),
                                Some("counted draws"),
                                true,
                            ))
                            .child(metric(
                                "INPUT LATENCY",
                                "unmeasured".to_string(),
                                Some("device timestamps unavailable"),
                                false,
                            )),
                    ),
            )
    }

    fn animation_card(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.animation.running;
        let phase = self.animation.phase;
        let frames = self.animation.frames;
        let color = if running { GREEN } else { MUTED };
        let marker = (phase * 0.96).clamp(0., 0.96);

        panel()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(section_title("ANIMATION", "stoppable · starts idle"))
                    .child(tag(if running { "RUNNING" } else { "IDLE" }, color)),
            )
            .child(
                div()
                    .relative()
                    .h(px(18.))
                    .w_full()
                    .rounded_full()
                    .border_1()
                    .border_color(rgb(LINE))
                    .bg(rgb(PANEL_ALT))
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left(relative(marker))
                            .size(px(16.))
                            .rounded_full()
                            .bg(rgb(color)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        action(if running { "STOP" } else { "START" }, color, PANEL_ALT)
                            .id("animation-toggle")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_animation();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child(format!("{frames} frames · 2.0 s cycle")),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child("Stop the animation to stop requesting frames."),
            )
    }

    fn scroll_card(&mut self) -> impl IntoElement {
        panel()
            .flex_1()
            .min_h(px(160.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(section_title("SCROLL AREA", "drag to pan"))
                    .child(tag(format!("{} ROWS", SCROLL_ROWS.len()), MUTED)),
            )
            .child(
                div()
                    .id("hello-scroll-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(LINE))
                    .bg(rgb(PANEL_ALT))
                    .children(
                        SCROLL_ROWS
                            .iter()
                            .enumerate()
                            .map(|(index, (title, detail))| {
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .px_3()
                                    .py_2()
                                    .border_b_1()
                                    .border_color(rgb(LINE))
                                    .child(
                                        div()
                                            .w(px(30.))
                                            .flex_shrink_0()
                                            .text_sm()
                                            .text_color(rgb(CYAN))
                                            .child(format!("{:02}", index + 1)),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div().text_sm().text_color(rgb(TEXT)).child(*title),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(MUTED))
                                                    .truncate()
                                                    .child(*detail),
                                            ),
                                    )
                                    .child(tag("ROW", MUTED))
                            }),
                    ),
            )
            .child(div().text_xs().text_color(rgb(MUTED)).child(
                "Touches that start here are outside the press target and are never claimed by it.",
            ))
    }

    fn log_card(&mut self) -> impl IntoElement {
        let dropped = self.log.dropped();
        let mut body = div()
            .id("hello-event-log")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1()
            .pr_1();
        if self.log.len() == 0 {
            body = body.child(
                div()
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child("No events yet. Touch the target or start the animation."),
            );
        } else {
            for entry in self.log.entries().rev() {
                body = body.child(log_row(entry));
            }
        }

        panel()
            .h(px(220.))
            .flex_shrink_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(section_title("EVENT LOG", "relative to panel start"))
                    .child(tag(
                        if dropped == 0 {
                            format!("{} EVENTS", self.log.len())
                        } else {
                            format!("{} EVENTS · {dropped} DROPPED", self.log.len())
                        },
                        MUTED,
                    )),
            )
            .child(body)
    }
}

impl Render for Hello {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders = self.renders.saturating_add(1);
        if self.verify_hold {
            if !self.hold_observer_installed {
                self.install_hold_observer(cx);
            }
            // A suppressed physical up has no widget event to carry it, so
            // the render that the backend callback requested consumes it.
            self.drain_hold_events();
        }
        if !self.boot_logged {
            self.boot_logged = true;
            let viewport = window.viewport_size();
            self.log.push_action(
                LogKind::System,
                format!(
                    "panel ready · {:.0}×{:.0} logical @ {:.2}× · no machine connection",
                    f32::from(viewport.width),
                    f32::from(viewport.height),
                    window.scale_factor()
                ),
            );
        }
        if self.animation.running {
            self.animation.tick();
            window.request_animation_frame();
        }

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .overflow_hidden()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .child(self.header(cx))
            .child(self.body(window, cx))
    }
}

struct AnimationState {
    running: bool,
    started: Option<Instant>,
    phase: f32,
    frames: u64,
}

impl Default for AnimationState {
    fn default() -> Self {
        Self {
            running: false,
            started: None,
            phase: 0.,
            frames: 0,
        }
    }
}

impl AnimationState {
    fn start(&mut self) {
        self.running = true;
        self.phase = 0.;
        self.started = Some(Instant::now());
    }

    fn stop(&mut self) {
        self.running = false;
    }

    /// Triangle wave over a two-second cycle, advanced once per requested
    /// frame. Only called while running.
    fn tick(&mut self) {
        if !self.running {
            return;
        }
        let Some(started) = self.started else {
            return;
        };
        let t = (started.elapsed().as_secs_f32() / 2.0) % 1.0;
        self.phase = if t <= 0.5 { t * 2.0 } else { (1.0 - t) * 2.0 };
        self.frames = self.frames.saturating_add(1);
    }
}

fn panel() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(rgb(LINE))
        .bg(rgb(PANEL))
}

fn section_title(title: impl Into<SharedString>, hint: impl Into<SharedString>) -> gpui::Div {
    let title: SharedString = title.into();
    let hint: SharedString = hint.into();
    div()
        .flex()
        .items_baseline()
        .gap_2()
        .child(
            div()
                .text_base()
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(TEXT))
                .child(title),
        )
        .child(div().text_xs().text_color(rgb(MUTED)).child(hint))
}

fn tag(label: impl Into<SharedString>, color: u32) -> gpui::Div {
    let label: SharedString = label.into();
    div()
        .flex_shrink_0()
        .px_2()
        .py_1()
        .rounded_full()
        .border_1()
        .border_color(rgb(color))
        .text_xs()
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(color))
        .child(label)
}

fn action(label: impl Into<SharedString>, color: u32, fill: u32) -> gpui::Div {
    let label: SharedString = label.into();
    div()
        .flex()
        .items_center()
        .justify_center()
        .h(px(44.))
        .px_4()
        .rounded_md()
        .border_1()
        .border_color(rgb(color))
        .bg(rgb(fill))
        .text_sm()
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(color))
        .cursor_pointer()
        .hover(move |style| style.bg(rgb(color)).text_color(rgb(BG)))
        .child(label)
}

fn step(number: &'static str, text: &'static str) -> gpui::Div {
    div()
        .flex()
        .items_start()
        .gap_2()
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .size(px(18.))
                .rounded_full()
                .bg(rgb(CYAN))
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(BG))
                .child(number),
        )
        .child(div().text_base().text_color(rgb(TEXT)).child(text))
}

fn metric(
    label: &'static str,
    value: String,
    note: Option<&'static str>,
    measured: bool,
) -> gpui::Div {
    let mut row = div()
        .flex()
        .flex_col()
        .gap_0p5()
        .child(div().text_xs().text_color(rgb(MUTED)).child(label))
        .child(
            div()
                .text_base()
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(if measured { TEXT } else { AMBER }))
                .child(value),
        );
    if let Some(note) = note {
        row = row.child(div().text_xs().text_color(rgb(MUTED)).child(note));
    }
    row
}

fn log_row(entry: &log::LogEntry) -> gpui::Div {
    let color = match entry.kind {
        LogKind::Touch => CYAN,
        LogKind::Press => AMBER,
        LogKind::Tap => GREEN,
        LogKind::Animation => VIOLET,
        LogKind::System => MUTED,
    };
    div()
        .flex()
        .items_start()
        .gap_2()
        .px_2()
        .py_1()
        .rounded_sm()
        .bg(rgb(PANEL_ALT))
        .child(
            div()
                .w(px(64.))
                .flex_shrink_0()
                .text_xs()
                .text_color(rgb(MUTED))
                .child(format_elapsed(entry.at)),
        )
        .child(tag(entry.kind.label(), color))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_base()
                .text_color(rgb(TEXT))
                .child(entry.text.clone()),
        )
}

fn rect_of(bounds: gpui::Bounds<Pixels>) -> Rect {
    Rect::new(
        f32::from(bounds.origin.x),
        f32::from(bounds.origin.y),
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
    )
}

/// The press target is the visible part of the canvas: its layout bounds
/// intersected with the content mask recorded by its hitbox.
fn target_rect(bounds: gpui::Bounds<Pixels>, mask: gpui::Bounds<Pixels>) -> Rect {
    rect_of(bounds.intersect(&mask))
}

/// Only `Started` needs the hovered-hitbox check. Later phases of an already
/// claimed contact must still be delivered when the contact is outside.
fn deliver_phase(phase: TouchPhase, hovered: bool) -> bool {
    phase != TouchPhase::Started || hovered
}

fn touch_sample(event: &TouchDragEvent) -> TouchSample {
    match event.phase {
        TouchPhase::Started => TouchSample::Started {
            x: f32::from(event.start_position.x),
            y: f32::from(event.start_position.y),
        },
        TouchPhase::Moved => TouchSample::Moved {
            x: f32::from(event.position.x),
            y: f32::from(event.position.y),
        },
        TouchPhase::Ended => TouchSample::Ended {
            x: f32::from(event.position.x),
            y: f32::from(event.position.y),
        },
        TouchPhase::Cancelled => TouchSample::Cancelled {
            x: f32::from(event.position.x),
            y: f32::from(event.position.y),
        },
    }
}

fn run() -> anyhow::Result<()> {
    // Install before `application()` so KMS startup records are captured too.
    log::install()
        .map_err(|error| anyhow::anyhow!("cannot install the panel log sink: {error}"))?;
    let selection = output_selection_from_env()?;
    if let OutputSelection::Pinned(pin) = &selection {
        // Record the requested display before opening the seat.
        eprintln!("{}", output_pin_line(pin));
    }
    let app = application(selection.into_options())?;
    let failed = Rc::new(Cell::new(false));
    let failure = failed.clone();
    app.run(move |cx| {
        let opened = cx.open_window(WindowOptions::default(), |_, cx| cx.new(|_| Hello::new()));
        let failure = failure.clone();
        cx.spawn(async move |cx| {
            if let Err(error) = opened.await {
                eprintln!("hello: cannot open window: {error:#}");
                failure.set(true);
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });
    anyhow::ensure!(!failed.get(), "window could not be opened");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hello: startup failed: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{bounds, point, size};

    fn drag_event(phase: TouchPhase, start: (f32, f32), position: (f32, f32)) -> TouchDragEvent {
        TouchDragEvent {
            phase,
            start_position: point(px(start.0), px(start.1)),
            position: point(px(position.0), px(position.1)),
        }
    }

    #[test]
    fn hold_evidence_requires_injection_cancel_lift_then_one_fresh_activation() {
        let mut hold = HoldEvidence::default();
        assert!(hold.backend(HoldEvent::Armed { hold: 1 }, 0).is_none());
        hold.pressed(1);
        assert_eq!(hold.stage, HoldStage::Holding);
        assert_eq!(
            hold.backend(HoldEvent::Injected { hold: 1 }, 1).as_deref(),
            Some("GPUI_KMS_HOLD_TIMER hold=1 action=injected cancels=1")
        );
        assert_eq!(hold.stage, HoldStage::Injected);

        assert_eq!(
            hold.platform_cancel(1, 1, 0).as_deref(),
            Some("GPUI_KMS_HOLD_CANCELLED hold=1 cancels=1")
        );
        assert_eq!(hold.stage, HoldStage::AwaitingLift);
        // A duplicate terminal cancel cannot report twice.
        assert!(hold.platform_cancel(1, 1, 0).is_none());
        // No activation is accepted before the original physical up.
        hold.pressed(2);
        assert!(hold.activated(1).is_none());

        assert_eq!(
            hold.backend(HoldEvent::Lifted { hold: 1 }, 1).as_deref(),
            Some("GPUI_KMS_HOLD_LIFT hold=1")
        );
        // The pre-lift claim spoiled the round.
        assert_eq!(hold.stage, HoldStage::Waiting);
    }

    #[test]
    fn hold_evidence_accepts_one_activation_after_lift() {
        let mut hold = HoldEvidence::default();
        hold.backend(HoldEvent::Armed { hold: 1 }, 0);
        hold.pressed(1);
        hold.backend(HoldEvent::Injected { hold: 1 }, 1);
        hold.platform_cancel(1, 1, 0);
        hold.backend(HoldEvent::Lifted { hold: 1 }, 1);
        assert_eq!(hold.stage, HoldStage::Ready);

        hold.pressed(2);
        assert_eq!(hold.stage, HoldStage::Recovering);
        assert_eq!(
            hold.activated(1).as_deref(),
            Some("GPUI_KMS_HOLD_RECOVERED hold=1 activations=1 delta=1")
        );
        assert_eq!(hold.stage, HoldStage::Recovered);
    }

    #[test]
    fn hold_evidence_does_not_attach_an_armed_hold_to_a_later_contact() {
        let mut hold = HoldEvidence::default();
        hold.backend(HoldEvent::Armed { hold: 1 }, 0);
        // The next sample did not claim the press (for example it started
        // outside the target). A later tap must not inherit this round.
        hold.no_claim();
        hold.pressed(2);
        assert_eq!(hold.stage, HoldStage::Waiting);
        assert!(hold.backend(HoldEvent::Injected { hold: 1 }, 1).is_none());
        assert!(hold.platform_cancel(2, 1, 0).is_none());
    }

    #[test]
    fn hold_evidence_rejects_unrelated_or_normal_cancellation() {
        // No backend injection: a platform cancel (seat/device loss) is not
        // hold evidence even when it is terminal.
        let mut unrelated = HoldEvidence::default();
        unrelated.backend(HoldEvent::Armed { hold: 1 }, 0);
        unrelated.pressed(1);
        assert!(unrelated.platform_cancel(1, 1, 0).is_none());
        assert_eq!(unrelated.stage, HoldStage::Waiting);

        // Slide-out already ended the claim.
        let mut moved = HoldEvidence::default();
        moved.backend(HoldEvent::Armed { hold: 1 }, 0);
        moved.pressed(1);
        moved.contact_ended(Some(1));
        assert!(moved.platform_cancel(1, 1, 0).is_none());
        assert_eq!(moved.stage, HoldStage::Waiting);

        // A backend abort (device/seat loss) spends the round.
        let mut lost = HoldEvidence::default();
        lost.backend(HoldEvent::Armed { hold: 1 }, 0);
        lost.pressed(1);
        assert_eq!(
            lost.backend(HoldEvent::Aborted { hold: 1 }, 0).as_deref(),
            Some("GPUI_KMS_HOLD_ABORT hold=1 reason=lost")
        );
        assert!(lost.platform_cancel(1, 1, 0).is_none());
    }

    #[test]
    fn hold_evidence_rejects_a_second_activation_before_recovery() {
        let mut hold = HoldEvidence::default();
        hold.backend(HoldEvent::Armed { hold: 1 }, 0);
        hold.pressed(1);
        hold.backend(HoldEvent::Injected { hold: 1 }, 1);
        hold.platform_cancel(1, 1, 0);
        hold.backend(HoldEvent::Lifted { hold: 1 }, 1);

        hold.pressed(2);
        // Two activations slipped in: not exactly one recovery.
        assert!(hold.activated(2).is_none());
        assert_eq!(hold.stage, HoldStage::Waiting);
    }

    #[test]
    fn started_uses_the_start_position_and_later_phases_use_the_current_one() {
        assert_eq!(
            touch_sample(&drag_event(TouchPhase::Started, (10., 20.), (30., 40.))),
            TouchSample::Started { x: 10., y: 20. }
        );
        assert_eq!(
            touch_sample(&drag_event(TouchPhase::Moved, (10., 20.), (30., 40.))),
            TouchSample::Moved { x: 30., y: 40. }
        );
        assert_eq!(
            touch_sample(&drag_event(TouchPhase::Ended, (10., 20.), (30., 40.))),
            TouchSample::Ended { x: 30., y: 40. }
        );
        assert_eq!(
            touch_sample(&drag_event(TouchPhase::Cancelled, (10., 20.), (30., 40.))),
            TouchSample::Cancelled { x: 30., y: 40. }
        );
    }

    #[test]
    fn element_bounds_become_the_target_rect() {
        let bounds = bounds(point(px(10.), px(20.)), size(px(300.), px(200.)));
        assert_eq!(rect_of(bounds), Rect::new(10., 20., 300., 200.));
    }

    #[test]
    fn press_target_is_clipped_to_the_hitbox_content_mask() {
        let target = bounds(point(px(10.), px(20.)), size(px(300.), px(200.)));
        let mask = bounds(point(px(0.), px(0.)), size(px(120.), px(500.)));
        assert_eq!(target_rect(target, mask), Rect::new(10., 20., 110., 200.));

        // No overlap: an empty rect, never the full target.
        let away = bounds(point(px(500.), px(500.)), size(px(10.), px(10.)));
        let clipped = target_rect(target, away);
        assert_eq!((clipped.width, clipped.height), (0., 0.));
    }

    #[test]
    fn only_started_is_gated_by_the_hovered_hitbox() {
        assert!(deliver_phase(TouchPhase::Started, true));
        assert!(!deliver_phase(TouchPhase::Started, false));
        // Later phases continue outside the hitbox so a claimed contact can
        // still be cancelled or released.
        for phase in [TouchPhase::Moved, TouchPhase::Ended, TouchPhase::Cancelled] {
            assert!(deliver_phase(phase, false), "{phase:?}");
        }
    }

    #[test]
    fn animation_is_idle_until_started_and_stops_ticking_after_stop() {
        let mut animation = AnimationState::default();
        animation.tick();
        assert_eq!(animation.frames, 0);

        animation.start();
        assert!(animation.running);
        animation.tick();
        assert_eq!(animation.frames, 1);
        assert!((0. ..=1.).contains(&animation.phase));

        animation.stop();
        animation.tick();
        assert_eq!(animation.frames, 1);
        assert!(!animation.running);
    }

    /// Production order: the claim (`Started`) is delivered before the backend
    /// can confirm the arm.
    fn injected_hold() -> HoldEvidence {
        let mut hold = HoldEvidence::default();
        hold.pressed(1);
        hold.backend(HoldEvent::Armed { hold: 1 }, 0);
        hold.backend(HoldEvent::Injected { hold: 1 }, 1);
        hold.platform_cancel(1, 1, 0);
        assert_eq!(hold.stage, HoldStage::AwaitingLift);
        hold
    }

    #[test]
    fn hold_evidence_three_event_batch_cannot_recover() {
        let mut hold = injected_hold();
        // One batch: second finger down, second finger up, original up.
        hold.pressed(2);
        assert!(hold.activated(1).is_none());
        assert_eq!(
            hold.backend(HoldEvent::Lifted { hold: 1 }, 1).as_deref(),
            Some("GPUI_KMS_HOLD_LIFT hold=1")
        );
        // The pre-lift contact spoils the round; no RECOVERED marker.
        assert_eq!(hold.stage, HoldStage::Waiting);
        assert!(hold.round.is_none());
    }

    #[test]
    fn hold_evidence_lift_without_a_widget_event_reaches_ready() {
        let mut hold = injected_hold();
        // The suppressed physical up produces no GPUI event. The backend
        // callback still delivers Lifted and the panel leaves AwaitingLift.
        assert_eq!(
            hold.backend(HoldEvent::Lifted { hold: 1 }, 1).as_deref(),
            Some("GPUI_KMS_HOLD_LIFT hold=1")
        );
        assert_eq!(hold.stage, HoldStage::Ready);
    }

    #[test]
    fn hold_evidence_long_recovery_press_keeps_the_round() {
        let mut hold = injected_hold();
        hold.backend(HoldEvent::Lifted { hold: 1 }, 1);
        assert_eq!(hold.stage, HoldStage::Ready);

        hold.pressed(2);
        assert_eq!(hold.stage, HoldStage::Recovering);
        // The backend is one-shot, so no second arm exists; even a stray one
        // cannot replace the round being recovered.
        assert!(hold.backend(HoldEvent::Armed { hold: 2 }, 0).is_none());
        assert_eq!(hold.round.as_ref().map(|round| round.hold), Some(1));
        assert!(
            hold.activated(1)
                .is_some_and(|line| line.contains("GPUI_KMS_HOLD_RECOVERED"))
        );
    }

    #[test]
    fn output_pin_is_opt_in_and_paired() {
        assert_eq!(
            output_selection(None, None).unwrap(),
            OutputSelection::Default
        );
        assert!(output_selection(Some(OsStr::new("/dev/dri/card1")), None).is_err());
        assert!(output_selection(None, Some(OsStr::new("DP-1"))).is_err());
        assert!(output_selection(Some(OsStr::new("")), Some(OsStr::new("DP-1"))).is_err());
        assert!(
            output_selection(Some(OsStr::new("/dev/dri/card1")), Some(OsStr::new(""))).is_err()
        );
    }

    #[test]
    fn output_pin_accepts_conventional_kernel_names() {
        for connector in ["DP-1", "HDMI-A-1", "eDP-1", "DSI-1", "Virtual-1"] {
            assert_eq!(
                output_selection(
                    Some(OsStr::new("/dev/dri/card0")),
                    Some(OsStr::new(connector))
                )
                .unwrap(),
                OutputSelection::Pinned(OutputPin {
                    device: PathBuf::from("/dev/dri/card0"),
                    connector: connector.to_owned(),
                })
            );
        }
    }

    #[test]
    fn output_pin_rejects_malformed_values() {
        for device in [
            "",
            "/dev/dri/card",
            "/dev/dri/cardx",
            "/dev/dri/card01",
            "/dev/dri/card1/../card0",
            "/dev/dri/renderD128",
            "card1",
        ] {
            assert!(
                output_selection(Some(OsStr::new(device)), Some(OsStr::new("DP-1"))).is_err(),
                "device {device:?}"
            );
        }
        for connector in [
            "", "DP", "DP-", "-1", "DP--1", "DP-1x", "DP 1", "DP/1", "DP-01", "1-1",
        ] {
            assert!(
                output_selection(
                    Some(OsStr::new("/dev/dri/card1")),
                    Some(OsStr::new(connector))
                )
                .is_err(),
                "connector {connector:?}"
            );
        }
    }

    #[test]
    fn output_pin_rejects_non_unicode_values() {
        use std::os::unix::ffi::OsStrExt;
        let bad = OsStr::from_bytes(b"/dev/dri/card\xff");
        assert!(output_selection(Some(bad), Some(OsStr::new("DP-1"))).is_err());
        assert!(output_selection(Some(OsStr::new("/dev/dri/card1")), Some(bad)).is_err());
    }

    #[test]
    fn output_selection_sets_options_and_keeps_legacy_defaults() {
        let legacy = OutputSelection::Default.into_options();
        assert_eq!(legacy.device, None);
        assert_eq!(legacy.connector, None);

        let pinned = output_selection(Some(OsStr::new("/dev/dri/card1")), Some(OsStr::new("DP-1")))
            .unwrap()
            .into_options();
        assert_eq!(
            pinned.device.as_deref(),
            Some(std::path::Path::new("/dev/dri/card1"))
        );
        assert_eq!(pinned.connector.as_deref(), Some("DP-1"));
    }

    #[test]
    fn output_pin_marker_is_exact() {
        let pin = OutputPin {
            device: PathBuf::from("/dev/dri/card1"),
            connector: "DP-1".to_owned(),
        };
        assert_eq!(
            output_pin_line(&pin),
            "GPUI_KMS_OUTPUT_PIN_V1 device=/dev/dri/card1 connector=DP-1"
        );
    }
}
