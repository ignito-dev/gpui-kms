//! Observe cancellation and release of stationary touch contacts.
//!
//! The KMS backend is the only place that can see both the production touch
//! tracker and the raw contact lifetime. This module carries a small,
//! identifier-free event stream from that backend to a diagnostic front end
//! (the `hello` example). Events carry a per-process hold number only: never a
//! device, slot, key, coordinate or hardware identifier.
//!
//! The observer is thread-local because the whole input and window path runs
//! on the main thread. It is installed only when the operator opts in with
//! `GPUI_KMS_VERIFY_HOLD=1`; ordinary runs never allocate or emit here.

use std::cell::{Cell, RefCell};

/// One correlated step in a held-contact round.
///
/// `hold` is a monotonically increasing round number, not a hardware or GPUI
/// contact id. It exists only so a log consumer can order the steps of one
/// round.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldEvent {
    /// A stationary contact armed a round. Emitted before its GPUI `Started`.
    Armed { hold: u64 },
    /// The round ended before injection (early lift, real motion, suspension).
    Disarmed { hold: u64 },
    /// The timer fired and exactly the armed contact was cancelled through the
    /// ordinary touch-cancel path. Emitted before the widget's `Cancelled`.
    Injected { hold: u64 },
    /// The timer fired but the armed contact was already gone, so nothing was
    /// cancelled. Ignore this round when checking cancellation.
    Missed { hold: u64 },
    /// The raw physical up for the injected contact was observed. GPUI never
    /// receives stale motion or up from that dead contact.
    Lifted { hold: u64 },
    /// The injected contact was lost without a physical up (device removal or
    /// seat loss). Recovery must not be claimed for this round.
    Aborted { hold: u64 },
}

type Observer = dyn Fn(HoldEvent);

thread_local! {
    static OBSERVER: RefCell<Option<Box<Observer>>> = const { RefCell::new(None) };
    /// Set by a widget that actually claimed a press-and-hold contact. The
    /// backend consumes it in delivery order to arm the parked contact.
    static CLAIM: Cell<bool> = const { Cell::new(false) };
}

/// Install the hold observer for this thread, replacing any previous one.
///
/// The callback runs synchronously on the input thread. It must not borrow
/// the input backend; the backend emits before it delivers GPUI actions.
pub fn observe(observer: impl Fn(HoldEvent) + 'static) {
    OBSERVER.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(observer));
    });
}

/// Remove the observer, if any.
pub fn clear() {
    OBSERVER.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

/// Tell the backend that the widget claimed the press-and-hold contact it
/// just received. Carries no device, slot, coordinate or hardware identifier.
pub fn claim() {
    CLAIM.with(|claim| claim.set(true));
}

/// Consume a claim once, in the same serialized turn that delivered the
/// claiming platform event.
pub(crate) fn take_claim() -> bool {
    CLAIM.with(|claim| claim.replace(false))
}

pub(crate) fn emit(event: HoldEvent) {
    OBSERVER.with(|slot| {
        if let Some(observer) = slot.borrow().as_ref() {
            observer(event);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn observer_receives_events_in_order_and_can_be_cleared() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let sink = seen.clone();
        observe(move |event| sink.borrow_mut().push(event));
        emit(HoldEvent::Armed { hold: 1 });
        emit(HoldEvent::Injected { hold: 1 });
        emit(HoldEvent::Lifted { hold: 1 });
        assert_eq!(
            *seen.borrow(),
            [
                HoldEvent::Armed { hold: 1 },
                HoldEvent::Injected { hold: 1 },
                HoldEvent::Lifted { hold: 1 },
            ]
        );
        clear();
        emit(HoldEvent::Aborted { hold: 1 });
        assert_eq!(seen.borrow().len(), 3);
    }
}
