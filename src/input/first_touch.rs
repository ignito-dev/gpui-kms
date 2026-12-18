//! One opt-in trace per platform, shared by the input router and window.
//! Decode runs ahead of routing for a whole batch, so track the native
//! lifetime independently of the GPUI ID assigned to the first down.

use super::{NativeEvent, TouchKind};
use crate::{clock, render::DrawResult};
use gpui::{TouchEvent, TouchId, TouchPhase};
use std::{cell::Cell, fmt, rc::Rc};

#[derive(Clone, Copy, Default)]
enum Raw {
    #[default]
    Waiting,
    Active(u64, i32),
    Finished,
}

#[derive(Clone, Copy, Default)]
enum Delivery {
    #[default]
    Unbound,
    Pending(TouchId),
    Started(TouchId),
    Finished,
}

#[derive(Default)]
pub(crate) struct FirstTouch {
    raw: Cell<Raw>,
    delivery: Cell<Delivery>,
    terminal: Cell<bool>,
    draws: Cell<u64>,
    presents: Cell<u64>,
    retries: Cell<u64>,
    trace_until: Cell<u64>,
    #[cfg(test)]
    pub(super) lines: std::cell::RefCell<Vec<String>>,
}

impl FirstTouch {
    pub(crate) fn from_env() -> Option<Rc<Self>> {
        Self::new(std::env::var("GPUI_KMS_TRACE_FIRST_TOUCH").ok().as_deref())
    }

    pub(super) fn new(value: Option<&str>) -> Option<Rc<Self>> {
        (value == Some("1")).then(|| {
            Rc::new(Self {
                trace_until: Cell::new(2),
                ..Self::default()
            })
        })
    }

    fn record(&self, stage: &str, details: fmt::Arguments<'_>) {
        let Ok(now) = clock(libc::CLOCK_MONOTONIC) else {
            return;
        };
        let line = format_args!(
            "GPUI_KMS_FIRST_TOUCH stage={stage} monotonic_ns={} draws={} presents={} retries={}{details}",
            now.as_nanos(),
            self.draws.get(),
            self.presents.get(),
            self.retries.get()
        );
        log::info!(target: "gpui_kms::first_touch", "{line}");
        #[cfg(test)]
        self.lines.borrow_mut().push(line.to_string());
    }

    pub(super) fn decoded(&self, event: &NativeEvent) {
        match (self.raw.get(), event) {
            (
                Raw::Waiting,
                NativeEvent::Touch {
                    device,
                    slot,
                    kind: TouchKind::Down,
                    ..
                },
            ) => {
                self.raw.set(Raw::Active(*device, *slot));
                self.trace_until.set(self.draws.get() + 2);
                self.record("raw_down", format_args!(""));
            }
            (
                Raw::Active(d, s),
                NativeEvent::Touch {
                    device, slot, kind, ..
                },
            ) if (d, s) == (*device, *slot) => {
                let stage = match kind {
                    TouchKind::Motion => return,
                    // A replacement down is not a native cancel. The router
                    // may still deliver a synthetic cancellation to GPUI.
                    TouchKind::Down => return self.raw.set(Raw::Finished),
                    TouchKind::Up => "raw_up",
                    TouchKind::Cancel => "raw_cancel",
                };
                self.raw.set(Raw::Finished);
                self.terminal();
                self.record(stage, format_args!(""));
            }
            (Raw::Active(d, _), NativeEvent::DeviceRemoved { id }) if d == *id => {
                self.raw.set(Raw::Finished);
            }
            _ => {}
        }
    }

    pub(super) fn suspend(&self) {
        if matches!(self.raw.get(), Raw::Active(..)) {
            self.raw.set(Raw::Finished);
        }
    }

    // Routing preserves down order. Consume even an unroutable first down
    // so a later finger can never stand in for a lost first contact.
    pub(super) fn bind(&self, id: Option<TouchId>) {
        if matches!(self.delivery.get(), Delivery::Unbound) {
            self.delivery
                .set(id.map_or(Delivery::Finished, Delivery::Pending));
        }
    }

    pub(crate) fn delivering(&self, event: &TouchEvent) {
        match (self.delivery.get(), event.phase) {
            (Delivery::Pending(id), TouchPhase::Started) if event.id == id => {
                self.delivery.set(Delivery::Started(id));
                self.record("gpui_began", format_args!(""));
            }
            (Delivery::Started(id), TouchPhase::Ended | TouchPhase::Cancelled)
                if event.id == id =>
            {
                self.delivery.set(Delivery::Finished);
                self.terminal();
                let stage = if event.phase == TouchPhase::Ended {
                    "gpui_ended"
                } else {
                    "gpui_cancelled"
                };
                self.record(stage, format_args!(""));
            }
            _ => {}
        }
    }

    // Two attempts each at startup, first down and first terminal. A GPUI
    // cancellation can precede the physical lift. Only rearm once.
    fn terminal(&self) {
        if !self.terminal.replace(true) {
            self.trace_until.set(self.draws.get() + 2);
        }
    }

    pub(crate) fn draw_start(&self) {
        self.draws.set(self.draws.get() + 1);
        if self.draws.get() <= self.trace_until.get() {
            self.record("draw_start", format_args!(""));
        }
    }

    // The synchronous renderer return is not evidence of scan-out.
    pub(crate) fn present_return(&self, result: &anyhow::Result<DrawResult>) {
        let trace = self.draws.get() <= self.trace_until.get();
        if let Ok(DrawResult { presented, redraw }) = result {
            let retry = !presented || *redraw;
            self.presents
                .set(self.presents.get() + u64::from(*presented));
            self.retries.set(self.retries.get() + u64::from(retry));
            if trace {
                let status = if retry { "retry" } else { "success" };
                self.record(
                    "present_return",
                    format_args!(" result={status} presented={presented} redraw={redraw}"),
                );
            }
        } else if trace {
            self.record("present_return", format_args!(" result=error"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        input::{
            InputAction, process_batch,
            tests::{add_device, router},
        },
        window::WindowEvents,
    };
    use TouchKind::*;

    #[test]
    fn exact_opt_in_only() {
        for value in [
            None,
            Some("0"),
            Some("true"),
            Some("01"),
            Some("1\n"),
            Some(" 1"),
        ] {
            assert!(FirstTouch::new(value).is_none());
        }
        assert!(FirstTouch::new(Some("1")).is_some());
    }

    fn touch(device: u64, slot: i32, kind: TouchKind) -> NativeEvent {
        NativeEvent::Touch {
            device,
            slot,
            kind,
            position: None,
        }
    }

    fn draw(trace: &FirstTouch, presented: bool, redraw: bool) {
        trace.draw_start();
        trace.present_return(&Ok(DrawResult { presented, redraw }));
    }

    #[test]
    fn failed_draw_has_a_matching_return_without_error_details() {
        let trace = FirstTouch::new(Some("1")).unwrap();
        trace.draw_start();
        trace.present_return(&Err(anyhow::anyhow!("driver details")));
        let lines = trace.lines.borrow();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("stage=draw_start "));
        assert!(lines[0].ends_with("draws=1 presents=0 retries=0"));
        assert!(lines[1].contains("stage=present_return "));
        assert!(lines[1].ends_with("draws=1 presents=0 retries=0 result=error"));
    }

    #[test]
    fn separate_budgets_keep_monotonic_order_and_cumulative_counts() {
        let trace = FirstTouch::new(Some("1")).unwrap();
        draw(&trace, false, false);
        draw(&trace, true, true);
        for _ in 2..1000 {
            draw(&trace, true, false);
        }
        assert_eq!(trace.lines.borrow().len(), 4);
        trace.decoded(&touch(1, 0, Down));
        trace.bind(Some(TouchId(7)));
        let mut event = TouchEvent {
            id: TouchId(7),
            phase: TouchPhase::Started,
            ..Default::default()
        };
        trace.delivering(&event);
        for _ in 0..1000 {
            trace.decoded(&touch(1, 0, Motion));
            draw(&trace, true, false);
        }
        assert_eq!(trace.lines.borrow().len(), 10);
        event.phase = TouchPhase::Cancelled;
        trace.delivering(&event);
        draw(&trace, true, false);
        draw(&trace, true, false);
        // A later physical lift following a synthetic cancel cannot rearm.
        trace.decoded(&touch(1, 0, Up));
        for _ in 0..1000 {
            trace.decoded(&touch(1, 0, Down));
            trace.decoded(&touch(1, 0, Up));
            draw(&trace, true, false);
        }
        let lines = trace.lines.borrow();
        assert_eq!(lines.len(), 16);
        assert!(lines[1].ends_with("result=retry presented=false redraw=false"));
        assert!(lines[3].ends_with("result=retry presented=true redraw=true"));
        assert!(lines[4].ends_with("draws=1000 presents=999 retries=2"));
        assert!(lines[6].contains("draws=1001 "));
        assert!(lines[11].contains("draws=2001 "));
        assert!(lines[14].ends_with(
            "draws=2002 presents=2001 retries=2 result=success presented=true redraw=false"
        ));
        let mut last = 0;
        for line in lines.iter() {
            assert!(line.starts_with("GPUI_KMS_FIRST_TOUCH stage="));
            let time: u128 = line
                .split_whitespace()
                .nth(2)
                .unwrap()
                .strip_prefix("monotonic_ns=")
                .unwrap()
                .parse()
                .unwrap();
            assert!(time >= last);
            last = time;
        }
    }

    // Mirror the decoder's batch boundary, then use the real router and
    // window admission checks. Only the first device is known.
    fn batch(events: Vec<NativeEvent>, install_after: usize) -> Vec<String> {
        let trace = FirstTouch::new(Some("1")).unwrap();
        let mut router = router();
        add_device(&mut router, 1, false, false, true);
        router.first_touch = Some(trace.clone());
        let mut window = WindowEvents::default();
        window.first_touch = Some(trace.clone());
        for event in &events {
            trace.decoded(event);
        }
        let actions = process_batch(&mut router, events);
        for (i, action) in actions.into_iter().enumerate() {
            if i == install_after {
                window.input.replace(Some(Box::new(|_| Default::default())));
            }
            if let InputAction::Platform(input) = action {
                window.deliver_input(input);
            }
        }
        trace
            .lines
            .borrow()
            .iter()
            .map(|line| {
                line.split_whitespace()
                    .nth(1)
                    .unwrap()
                    .strip_prefix("stage=")
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn batch_binds_only_the_first_down_and_its_own_terminal() {
        assert_eq!(
            batch(
                vec![
                    touch(1, 0, Down),
                    touch(1, 1, Down),
                    touch(2, 0, Up),
                    touch(1, 1, Up),
                    touch(1, 0, Cancel)
                ],
                0
            ),
            ["raw_down", "raw_cancel", "gpui_began", "gpui_cancelled"]
        );
        assert_eq!(
            batch(
                vec![touch(1, 0, Down), touch(1, 0, Down), touch(1, 0, Up)],
                0
            ),
            ["raw_down", "gpui_began", "gpui_cancelled"]
        );
        assert_eq!(
            batch(vec![touch(1, 0, Down), touch(1, 0, Up)], 0),
            ["raw_down", "raw_up", "gpui_began", "gpui_ended"]
        );
    }

    #[test]
    fn missed_start_cannot_be_replaced_by_a_later_delivery() {
        for (device, install_after) in [(1, 1), (2, 0)] {
            assert_eq!(
                batch(
                    vec![
                        touch(device, 0, Down),
                        touch(device, 0, Up),
                        touch(1, 0, Down),
                        touch(1, 0, Up)
                    ],
                    install_after
                ),
                ["raw_down", "raw_up"]
            );
        }
    }
}
