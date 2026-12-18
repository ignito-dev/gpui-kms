//! Press-and-hold state machine and touch-drag adapter for the hello panel.
//!
//! These types are deliberately independent of GPUI and of the window, so the
//! gesture edge cases can be unit-tested without a display. [`PressMachine`]
//! owns the activation policy: one contact at a time, cancel on exit, no
//! re-arming until that contact is lifted, and exactly one activation on a
//! release inside the target.
//!
//! [`PressAdapter`] translates the phase stream of `gpui::TouchDragEvent` into
//! contact events. `TouchDragEvent` carries no `TouchId`, so the adapter
//! allocates its own contact number when the panel claims a `Started` phase.
//! GPUI 0.3.0 recognizes one contact at a time and does not offer a second
//! touch drag while the first is claimed; the machine still enforces that rule
//! so it is covered by tests rather than assumed.

/// What the press machine decided for one contact event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PressOutcome {
    /// No state change; stale, duplicate or second-contact event.
    Ignored,
    /// A contact started inside the target and is now held.
    Pressed,
    /// The held press was cleared by leaving the target or by a platform
    /// cancel. It will not re-arm until the contact ends.
    Cancelled,
    /// Released inside the target; the activation count increased by one.
    Activated,
    /// Released after the press was already cancelled; no activation.
    ReleasedAfterCancel,
}

impl PressOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ignored => "ignored",
            Self::Pressed => "pressed",
            Self::Cancelled => "cancelled",
            Self::Activated => "activated",
            Self::ReleasedAfterCancel => "released after cancel",
        }
    }
}

/// A contact event as the machine understands it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContactEvent {
    Started {
        id: u64,
        inside: bool,
    },
    Moved {
        id: u64,
        inside: bool,
    },
    /// The contact lifted at `inside` (or outside it). The position is part of
    /// the event so a release outside without an intervening move is a
    /// cancellation, never an activation.
    Ended {
        id: u64,
        inside: bool,
    },
    Cancelled {
        id: u64,
    },
}

#[derive(Clone, Copy, Debug)]
struct ActiveContact {
    id: u64,
    /// The contact left the target. The press stays cleared until it ends.
    outside: bool,
}

/// Activation policy for the press-and-hold control.
#[derive(Debug, Default)]
pub struct PressMachine {
    active: Option<ActiveContact>,
    activations: u32,
    cancellations: u32,
    last_outcome: Option<PressOutcome>,
}

impl PressMachine {
    pub fn handle(&mut self, event: ContactEvent) -> PressOutcome {
        let outcome = match event {
            ContactEvent::Started { id, inside } => match self.active {
                // A second contact can never complete or replace the first.
                Some(_) => PressOutcome::Ignored,
                None if inside => {
                    self.active = Some(ActiveContact { id, outside: false });
                    PressOutcome::Pressed
                }
                None => PressOutcome::Ignored,
            },
            ContactEvent::Moved { id, inside } => match self.active {
                Some(active) if active.id == id && !active.outside && !inside => {
                    if let Some(active) = self.active.as_mut() {
                        active.outside = true;
                    }
                    self.cancellations = self.cancellations.saturating_add(1);
                    PressOutcome::Cancelled
                }
                // Moving back inside does not re-arm a cancelled press.
                _ => PressOutcome::Ignored,
            },
            ContactEvent::Ended { id, inside } => match self.active {
                Some(active) if active.id == id => {
                    self.active = None;
                    if active.outside {
                        // Already counted when the contact left the target.
                        PressOutcome::ReleasedAfterCancel
                    } else if !inside {
                        // Lifted outside without a prior move: cancel exactly
                        // once and never activate.
                        self.cancellations = self.cancellations.saturating_add(1);
                        PressOutcome::Cancelled
                    } else {
                        self.activations = self.activations.saturating_add(1);
                        PressOutcome::Activated
                    }
                }
                // An end for another contact (or a duplicate end) leaves the
                // current press alone.
                _ => PressOutcome::Ignored,
            },
            ContactEvent::Cancelled { id } => match self.active {
                Some(active) if active.id == id => {
                    self.active = None;
                    if !active.outside {
                        self.cancellations = self.cancellations.saturating_add(1);
                    }
                    PressOutcome::Cancelled
                }
                _ => PressOutcome::Ignored,
            },
        };
        if outcome != PressOutcome::Ignored {
            self.last_outcome = Some(outcome);
        }
        outcome
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn is_held(&self) -> bool {
        self.active.is_some_and(|active| !active.outside)
    }

    pub fn is_cancelled_awaiting_lift(&self) -> bool {
        self.active.is_some_and(|active| active.outside)
    }

    pub fn active_id(&self) -> Option<u64> {
        self.active.map(|active| active.id)
    }

    pub fn activations(&self) -> u32 {
        self.activations
    }

    pub fn cancellations(&self) -> u32 {
        self.cancellations
    }

    pub fn last_outcome(&self) -> Option<PressOutcome> {
        self.last_outcome
    }

    /// Clear the counters and the last result without touching a live press.
    pub fn reset_counts(&mut self) {
        self.activations = 0;
        self.cancellations = 0;
        self.last_outcome = None;
    }
}

/// Rectangle in logical window coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }
}

/// The part of a `TouchDragEvent` the panel acts on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TouchSample {
    Started { x: f32, y: f32 },
    Moved { x: f32, y: f32 },
    Ended { x: f32, y: f32 },
    Cancelled { x: f32, y: f32 },
}

/// Result of feeding one sample to the adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchResult {
    /// The caller must call `Window::prevent_default()` for this event. Only a
    /// `Started` inside the target is ever claimed.
    pub claimed: bool,
    pub outcome: PressOutcome,
}

/// Maps the GPUI touch-drag phase stream onto one [`PressMachine`].
#[derive(Debug)]
pub struct PressAdapter {
    machine: PressMachine,
    bounds: Rect,
    next_id: u64,
    active_id: Option<u64>,
}

impl PressAdapter {
    pub fn new(bounds: Rect) -> Self {
        Self {
            machine: PressMachine::default(),
            bounds,
            next_id: 1,
            active_id: None,
        }
    }

    /// The target moved (or was laid out); later samples use these bounds.
    pub fn set_bounds(&mut self, bounds: Rect) {
        self.bounds = bounds;
    }

    pub fn handle(&mut self, sample: TouchSample) -> TouchResult {
        match sample {
            TouchSample::Started { x, y } => {
                // A second contact while one is held is never claimed. GPUI
                // should not offer it, but the adapter stays defensive.
                if self.active_id.is_some() || !self.bounds.contains(x, y) {
                    TouchResult {
                        claimed: false,
                        outcome: PressOutcome::Ignored,
                    }
                } else {
                    let id = self.next_id;
                    self.next_id = self.next_id.saturating_add(1);
                    let outcome = self
                        .machine
                        .handle(ContactEvent::Started { id, inside: true });
                    if outcome == PressOutcome::Pressed {
                        self.active_id = Some(id);
                    }
                    TouchResult {
                        claimed: outcome == PressOutcome::Pressed,
                        outcome,
                    }
                }
            }
            TouchSample::Moved { x, y } => match self.active_id {
                Some(id) => TouchResult {
                    claimed: false,
                    outcome: self.machine.handle(ContactEvent::Moved {
                        id,
                        inside: self.bounds.contains(x, y),
                    }),
                },
                None => TouchResult {
                    claimed: false,
                    outcome: PressOutcome::Ignored,
                },
            },
            TouchSample::Ended { x, y } => match self.active_id.take() {
                Some(id) => TouchResult {
                    claimed: false,
                    outcome: self.machine.handle(ContactEvent::Ended {
                        id,
                        inside: self.bounds.contains(x, y),
                    }),
                },
                None => TouchResult {
                    claimed: false,
                    outcome: PressOutcome::Ignored,
                },
            },
            TouchSample::Cancelled { .. } => match self.active_id.take() {
                Some(id) => TouchResult {
                    claimed: false,
                    outcome: self.machine.handle(ContactEvent::Cancelled { id }),
                },
                None => TouchResult {
                    claimed: false,
                    outcome: PressOutcome::Ignored,
                },
            },
        }
    }

    pub fn machine(&self) -> &PressMachine {
        &self.machine
    }

    pub fn reset_counts(&mut self) {
        self.machine.reset_counts();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: Rect = Rect::new(100., 50., 200., 100.);

    fn started(x: f32, y: f32) -> TouchSample {
        TouchSample::Started { x, y }
    }
    fn moved(x: f32, y: f32) -> TouchSample {
        TouchSample::Moved { x, y }
    }
    fn ended(x: f32, y: f32) -> TouchSample {
        TouchSample::Ended { x, y }
    }
    fn cancelled(x: f32, y: f32) -> TouchSample {
        TouchSample::Cancelled { x, y }
    }

    #[test]
    fn start_inside_claims_and_release_activates_once() {
        let mut adapter = PressAdapter::new(TARGET);
        let start = adapter.handle(started(150., 100.));
        assert!(start.claimed);
        assert_eq!(start.outcome, PressOutcome::Pressed);
        assert_eq!(adapter.machine().active_id(), Some(1));

        let end = adapter.handle(ended(150., 100.));
        assert!(!end.claimed);
        assert_eq!(end.outcome, PressOutcome::Activated);
        assert_eq!(adapter.machine().activations(), 1);
        assert_eq!(adapter.machine().active_id(), None);
    }

    #[test]
    fn duplicate_end_is_ignored() {
        let mut adapter = PressAdapter::new(TARGET);
        adapter.handle(started(150., 100.));
        assert_eq!(
            adapter.handle(ended(150., 100.)).outcome,
            PressOutcome::Activated
        );
        assert_eq!(
            adapter.handle(ended(150., 100.)).outcome,
            PressOutcome::Ignored
        );
        assert_eq!(adapter.machine().activations(), 1);
    }

    #[test]
    fn start_outside_is_not_claimed() {
        let mut adapter = PressAdapter::new(TARGET);
        let start = adapter.handle(started(10., 10.));
        assert!(!start.claimed);
        assert_eq!(start.outcome, PressOutcome::Ignored);
        assert_eq!(adapter.machine().active_id(), None);
        assert_eq!(
            adapter.handle(ended(10., 10.)).outcome,
            PressOutcome::Ignored
        );
    }

    #[test]
    fn slide_out_cancels_and_does_not_rearm_until_lift() {
        let mut adapter = PressAdapter::new(TARGET);
        adapter.handle(started(150., 100.));

        assert_eq!(
            adapter.handle(moved(10., 10.)).outcome,
            PressOutcome::Cancelled
        );
        assert!(adapter.machine().is_cancelled_awaiting_lift());
        // Back inside while the same contact is down: still cancelled.
        assert_eq!(
            adapter.handle(moved(150., 100.)).outcome,
            PressOutcome::Ignored
        );
        assert!(adapter.machine().is_cancelled_awaiting_lift());
        // A second contact cannot re-arm it either.
        assert!(!adapter.handle(started(150., 100.)).claimed);

        assert_eq!(
            adapter.handle(ended(150., 100.)).outcome,
            PressOutcome::ReleasedAfterCancel
        );
        assert_eq!(adapter.machine().activations(), 0);

        // The next contact is fresh and activates normally.
        assert!(adapter.handle(started(150., 100.)).claimed);
        assert_eq!(
            adapter.handle(ended(150., 100.)).outcome,
            PressOutcome::Activated
        );
        assert_eq!(adapter.machine().activations(), 1);
    }

    #[test]
    fn platform_cancel_clears_once_and_next_contact_gets_a_fresh_id() {
        let mut adapter = PressAdapter::new(TARGET);
        adapter.handle(started(150., 100.));
        let first = adapter.machine().active_id().unwrap();

        assert_eq!(
            adapter.handle(cancelled(150., 100.)).outcome,
            PressOutcome::Cancelled
        );
        assert!(!adapter.machine().is_active());
        // A duplicate cancel and a late end change nothing.
        assert_eq!(
            adapter.handle(cancelled(150., 100.)).outcome,
            PressOutcome::Ignored
        );
        assert_eq!(
            adapter.handle(ended(150., 100.)).outcome,
            PressOutcome::Ignored
        );
        assert_eq!(adapter.machine().activations(), 0);

        assert!(adapter.handle(started(150., 100.)).claimed);
        assert!(adapter.machine().active_id().unwrap() > first);
    }

    #[test]
    fn second_start_is_not_claimed_while_held() {
        let mut adapter = PressAdapter::new(TARGET);
        adapter.handle(started(150., 100.));
        // Defensive path: a second Started while held is not claimed. The
        // adapter cannot see a TouchId, so it deliberately ignores it rather
        // than letting it replace the first contact.
        assert!(!adapter.handle(started(160., 110.)).claimed);
        assert_eq!(adapter.machine().active_id(), Some(1));
        assert_eq!(
            adapter.handle(ended(150., 100.)).outcome,
            PressOutcome::Activated
        );
        assert_eq!(adapter.machine().activations(), 1);
    }

    #[test]
    fn movement_without_a_contact_is_ignored() {
        let mut adapter = PressAdapter::new(TARGET);
        assert_eq!(
            adapter.handle(moved(150., 100.)).outcome,
            PressOutcome::Ignored
        );
    }

    #[test]
    fn machine_rejects_a_second_contact_directly() {
        let mut machine = PressMachine::default();
        assert_eq!(
            machine.handle(ContactEvent::Started {
                id: 1,
                inside: true
            }),
            PressOutcome::Pressed
        );
        assert_eq!(
            machine.handle(ContactEvent::Started {
                id: 2,
                inside: true
            }),
            PressOutcome::Ignored
        );
        assert_eq!(
            machine.handle(ContactEvent::Ended {
                id: 2,
                inside: true
            }),
            PressOutcome::Ignored
        );
        assert_eq!(machine.active_id(), Some(1));
        assert_eq!(
            machine.handle(ContactEvent::Ended {
                id: 1,
                inside: true
            }),
            PressOutcome::Activated
        );
        assert_eq!(machine.activations(), 1);
    }

    #[test]
    fn machine_does_not_start_a_contact_outside_the_target() {
        let mut machine = PressMachine::default();
        assert_eq!(
            machine.handle(ContactEvent::Started {
                id: 1,
                inside: false
            }),
            PressOutcome::Ignored
        );
        assert!(!machine.is_active());
    }

    #[test]
    fn machine_cancel_after_exit_does_not_double_count() {
        let mut machine = PressMachine::default();
        machine.handle(ContactEvent::Started {
            id: 1,
            inside: true,
        });
        assert_eq!(
            machine.handle(ContactEvent::Moved {
                id: 1,
                inside: false
            }),
            PressOutcome::Cancelled
        );
        assert_eq!(machine.cancellations(), 1);
        assert_eq!(
            machine.handle(ContactEvent::Cancelled { id: 1 }),
            PressOutcome::Cancelled
        );
        assert_eq!(machine.cancellations(), 1);
        assert!(!machine.is_active());
    }

    #[test]
    fn rect_edges_are_half_open() {
        let rect = Rect::new(10., 20., 30., 40.);
        assert!(rect.contains(10., 20.));
        assert!(rect.contains(39.9, 59.9));
        assert!(!rect.contains(40., 30.));
        assert!(!rect.contains(20., 60.));
    }

    #[test]
    fn end_outside_without_a_move_cancels_once_and_never_activates() {
        let mut adapter = PressAdapter::new(TARGET);
        adapter.handle(started(150., 100.));

        // The contact lifts outside without any Moved sample first.
        let end = adapter.handle(ended(10., 10.));
        assert!(!end.claimed);
        assert_eq!(end.outcome, PressOutcome::Cancelled);
        assert!(!adapter.machine().is_active());
        assert_eq!(adapter.machine().activations(), 0);
        assert_eq!(adapter.machine().cancellations(), 1);

        // A duplicate end is ignored and does not count again.
        assert_eq!(
            adapter.handle(ended(10., 10.)).outcome,
            PressOutcome::Ignored
        );
        assert_eq!(adapter.machine().activations(), 0);
        assert_eq!(adapter.machine().cancellations(), 1);
    }

    #[test]
    fn end_outside_after_slide_out_does_not_double_count() {
        let mut adapter = PressAdapter::new(TARGET);
        adapter.handle(started(150., 100.));
        assert_eq!(
            adapter.handle(moved(10., 10.)).outcome,
            PressOutcome::Cancelled
        );
        assert_eq!(adapter.machine().cancellations(), 1);

        assert_eq!(
            adapter.handle(ended(10., 10.)).outcome,
            PressOutcome::ReleasedAfterCancel
        );
        assert_eq!(adapter.machine().activations(), 0);
        assert_eq!(adapter.machine().cancellations(), 1);
    }

    #[test]
    fn end_inside_still_activates_after_a_move_back_inside() {
        let mut adapter = PressAdapter::new(TARGET);
        adapter.handle(started(150., 100.));
        adapter.handle(moved(10., 10.));
        // A cancelled press does not re-arm, even when the final position is
        // back inside the target.
        assert_eq!(
            adapter.handle(ended(150., 100.)).outcome,
            PressOutcome::ReleasedAfterCancel
        );
        assert_eq!(adapter.machine().activations(), 0);
        assert_eq!(adapter.machine().cancellations(), 1);
    }
}
