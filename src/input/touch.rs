//! Contact lifetimes for all touch devices and slots.
//!
//! GPUI 0.3.0 recognizes one contact at a time, but every raw contact is
//! still tracked: a second finger must never be able to complete the first
//! press, and each contact must end exactly once even when the device is
//! unplugged or the session is lost. IDs are allocated from one counter for
//! the whole seat and are never reused.

use crate::hold::HoldEvent;
use gpui::{Pixels, Point, TouchEvent, TouchId, TouchPhase};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// Opaque identity of one libinput device for the lifetime of its events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ContactKey {
    device: DeviceId,
    slot: i32,
}

#[derive(Clone, Copy, Debug)]
struct Contact {
    id: TouchId,
    position: Point<Pixels>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchKind {
    Down,
    Motion,
    Up,
    Cancel,
}

/// A decoded touch sample. `position` is `None` when libinput has no
/// coordinate for this event (an up or cancel without a position).
#[derive(Clone, Copy, Debug)]
pub struct TouchSample {
    pub device: DeviceId,
    pub slot: i32,
    pub kind: TouchKind,
    pub position: Option<Point<Pixels>>,
}

/// Tracks every active contact and hands out fresh GPUI touch IDs.
#[derive(Debug, Default)]
pub struct TouchTracker {
    next_id: u64,
    contacts: HashMap<ContactKey, Contact>,
}

impl TouchTracker {
    /// Feed one decoded sample. Returns the GPUI events to dispatch.
    ///
    /// A new down on an occupied slot first cancels the stale contact, so a
    /// missed up can never leave two lives for one slot. Motion and up for an
    /// unknown contact are late events and are discarded.
    pub fn handle(&mut self, sample: TouchSample) -> Vec<TouchEvent> {
        let key = ContactKey {
            device: sample.device,
            slot: sample.slot,
        };
        match sample.kind {
            TouchKind::Down => {
                let mut events = self.cancel_key(key);
                let position = sample.position.unwrap_or_default();
                let id = self.allocate();
                self.contacts.insert(key, Contact { id, position });
                events.push(touch(id, TouchPhase::Started, position));
                events
            }
            TouchKind::Motion => {
                let Some(contact) = self.contacts.get_mut(&key) else {
                    return Vec::new();
                };
                if let Some(position) = sample.position {
                    contact.position = position;
                }
                vec![touch(contact.id, TouchPhase::Moved, contact.position)]
            }
            TouchKind::Up => {
                let Some(contact) = self.contacts.remove(&key) else {
                    return Vec::new();
                };
                let position = sample.position.unwrap_or(contact.position);
                vec![touch(contact.id, TouchPhase::Ended, position)]
            }
            TouchKind::Cancel => self.cancel_key(key),
        }
    }

    /// Cancel every contact of one device once. Called on device removal.
    pub fn cancel_device(&mut self, device: DeviceId) -> Vec<TouchEvent> {
        self.cancel_where(|key| key.device == device)
    }

    /// Cancel exactly the contact on one device and slot, if it still exists.
    /// Used by the opt-in hold diagnostic so a second contact is untouched.
    pub fn cancel_contact(&mut self, device: DeviceId, slot: i32) -> Vec<TouchEvent> {
        self.cancel_key(ContactKey { device, slot })
    }

    /// Cancel every contact once. Called when the seat is disabled or lost.
    pub fn cancel_all(&mut self) -> Vec<TouchEvent> {
        self.cancel_where(|_| true)
    }

    pub fn active(&self) -> usize {
        self.contacts.len()
    }

    /// The active contact for a device and slot, for diagnostics and tests.
    pub fn contact(&self, device: DeviceId, slot: i32) -> Option<TouchId> {
        self.contacts
            .get(&ContactKey { device, slot })
            .map(|c| c.id)
    }

    fn allocate(&mut self) -> TouchId {
        let id = TouchId(self.next_id);
        self.next_id += 1;
        id
    }

    fn cancel_key(&mut self, key: ContactKey) -> Vec<TouchEvent> {
        self.cancel_where(|candidate| *candidate == key)
    }

    fn cancel_where(&mut self, keep: impl Fn(&ContactKey) -> bool) -> Vec<TouchEvent> {
        let mut keys: Vec<_> = self
            .contacts
            .keys()
            .copied()
            .filter(|key| keep(key))
            .collect();
        // Deterministic delivery order independent of hash iteration.
        keys.sort_by_key(|key| self.contacts[key].id);
        keys.into_iter()
            .filter_map(|key| {
                let contact = self.contacts.remove(&key)?;
                Some(touch(contact.id, TouchPhase::Cancelled, contact.position))
            })
            .collect()
    }
}

fn touch(id: TouchId, phase: TouchPhase, position: Point<Pixels>) -> TouchEvent {
    TouchEvent {
        id,
        phase,
        position,
        ..Default::default()
    }
}

/// Opt-in cancellation of a stationary touch contact.
///
/// When enabled it watches one contact and, after it has stayed stationary for
/// [`HOLD_DELAY`], exposes a deadline for the backend to cancel that exact
/// contact through the ordinary [`TouchTracker`] path. It never changes widget
/// state directly: the resulting `TouchPhase::Cancelled` travels to GPUI like
/// any other platform cancellation.
///
/// Motion within [`HOLD_STILL_RADIUS`] is panel jitter and does not restart the
/// hold. A real move restarts it. An up or cancel disarms it, so an early lift
/// can never be cancelled afterwards. A down on an occupied slot is a new
/// contact and restarts the hold. After an injection the round is permanently
/// disarmed and only waits for the matching physical up; it can never inject
/// twice or cancel another contact.
#[derive(Debug, Default)]
pub struct HoldDiagnostic {
    enabled: bool,
    next_hold: u64,
    state: HoldState,
    /// A down contact GPUI has not claimed yet. Only a claimed contact may
    /// become a hold, so the raw down is parked here until the widget's
    /// handshake arrives.
    pending: Vec<PendingContact>,
    /// A round already injected. The diagnostic is one-shot: no later contact
    /// (including the recovery tap) can arm another hold in this process.
    spent: bool,
}

#[derive(Clone, Copy, Debug)]
struct PendingContact {
    touch: TouchId,
    key: ContactKey,
    anchor: Option<Point<Pixels>>,
    at: Instant,
}

#[derive(Clone, Copy, Debug, Default)]
enum HoldState {
    #[default]
    Idle,
    Armed(HeldContact),
    /// The timer already fired and the production tracker cancelled this
    /// contact. Keep watching raw samples for its physical up. No new hold can
    /// arm until that up (or an abort) arrives.
    AwaitingLift {
        hold: u64,
        key: ContactKey,
    },
}

#[derive(Clone, Copy, Debug)]
struct HeldContact {
    hold: u64,
    key: ContactKey,
    anchor: Option<Point<Pixels>>,
    deadline: Instant,
}

/// The one contact a due hold may cancel. Device and slot stay inside the
/// backend; only `hold` is ever exposed as evidence.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HoldContact {
    pub(crate) hold: u64,
    pub(crate) device: DeviceId,
    pub(crate) slot: i32,
}

pub const HOLD_DELAY: Duration = Duration::from_secs(2);
/// Movement below this distance is treated as a stationary finger.
const HOLD_STILL_RADIUS: f32 = 12.;

impl HoldDiagnostic {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            next_hold: 1,
            state: HoldState::Idle,
            pending: Vec::new(),
            spent: false,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Feed one raw sample. `now` is explicit so the policy is deterministic
    /// in tests. `started` is the GPUI touch id the production tracker handed
    /// out for a down sample; it identifies the contact a later claim refers
    /// to without exposing device or slot outside the backend.
    ///
    /// Every returned event belongs to the caller's serialized action queue,
    /// in the same order as the platform events from this sample.
    pub fn observe_contact(
        &mut self,
        sample: TouchSample,
        now: Instant,
        started: Option<TouchId>,
    ) -> Vec<HoldEvent> {
        let mut events = Vec::new();
        if !self.enabled {
            return events;
        }
        let key = ContactKey {
            device: sample.device,
            slot: sample.slot,
        };
        match self.state {
            HoldState::Idle => match sample.kind {
                TouchKind::Down if !self.spent => {
                    if let Some(touch) = started {
                        self.pending.retain(|pending| pending.key != key);
                        self.pending.push(PendingContact {
                            touch,
                            key,
                            anchor: sample.position,
                            at: now,
                        });
                    }
                }
                // A contact that ended before it was claimed can never be a
                // hold, and a later claim must not resurrect it.
                TouchKind::Up | TouchKind::Cancel => {
                    self.pending.retain(|pending| pending.key != key);
                }
                _ => {}
            },
            HoldState::Armed(held) => match sample.kind {
                // A second finger never replaces, moves, lifts or disarms the
                // first hold.
                TouchKind::Down if held.key != key => {}
                // The tracker treats a down on the same slot as a new contact.
                TouchKind::Down => {
                    events.push(HoldEvent::Disarmed { hold: held.hold });
                    self.state = HoldState::Idle;
                    if let Some(touch) = started {
                        self.pending.retain(|pending| pending.key != key);
                        self.pending.push(PendingContact {
                            touch,
                            key,
                            anchor: sample.position,
                            at: now,
                        });
                    }
                }
                TouchKind::Motion if held.key == key => {
                    let Some(position) = sample.position else {
                        return events;
                    };
                    let moved = held
                        .anchor
                        .is_none_or(|anchor| distance(anchor, position) >= HOLD_STILL_RADIUS);
                    if moved {
                        self.state = HoldState::Armed(HeldContact {
                            anchor: Some(position),
                            deadline: now + HOLD_DELAY,
                            ..held
                        });
                    }
                }
                TouchKind::Motion => {}
                TouchKind::Up | TouchKind::Cancel if held.key == key => {
                    events.push(HoldEvent::Disarmed { hold: held.hold });
                    self.state = HoldState::Idle;
                    self.pending.retain(|pending| pending.key != key);
                }
                // An unrelated finger's up must not disarm the hold.
                TouchKind::Up | TouchKind::Cancel => {
                    self.pending.retain(|pending| pending.key != key);
                }
            },
            HoldState::AwaitingLift { hold, key: held } => match sample.kind {
                // The physical up is the only event that completes the round.
                // The tracker has already forgotten this contact, so this
                // sample produces no GPUI action.
                TouchKind::Up if held == key => {
                    events.push(HoldEvent::Lifted { hold });
                    self.state = HoldState::Idle;
                    self.spent = true;
                }
                // No physical up will be attributed after a replacement or an
                // external cancel. Abort rather than let a later tap inherit
                // this round's evidence.
                TouchKind::Down | TouchKind::Cancel if held == key => {
                    events.push(HoldEvent::Aborted { hold });
                    self.state = HoldState::Idle;
                    self.spent = true;
                }
                TouchKind::Up | TouchKind::Cancel => {
                    self.pending.retain(|pending| pending.key != key);
                }
                _ => {}
            },
        }
        events
    }

    /// The widget claimed this GPUI touch. Arm only the parked contact for it,
    /// and only while no round is active or recovering.
    pub(crate) fn claim(&mut self, touch: TouchId) -> Option<HoldEvent> {
        if !self.enabled || self.spent || !matches!(self.state, HoldState::Idle) {
            return None;
        }
        let index = self
            .pending
            .iter()
            .position(|pending| pending.touch == touch)?;
        let pending = self.pending.remove(index);
        self.pending.retain(|other| other.key != pending.key);
        self.arm(pending.key, pending.anchor, pending.at)
    }

    fn arm(
        &mut self,
        key: ContactKey,
        anchor: Option<Point<Pixels>>,
        at: Instant,
    ) -> Option<HoldEvent> {
        if self.spent {
            return None;
        }
        let hold = self.next_hold;
        self.next_hold = self.next_hold.saturating_add(1);
        self.state = HoldState::Armed(HeldContact {
            hold,
            key,
            anchor,
            deadline: at + HOLD_DELAY,
        });
        Some(HoldEvent::Armed { hold })
    }

    /// When the armed hold should be cancelled.
    pub fn deadline(&self) -> Option<Instant> {
        match self.state {
            HoldState::Armed(held) => Some(held.deadline),
            _ => None,
        }
    }

    /// Consume a due deadline once. The caller must cancel exactly the
    /// returned contact through the production tracker and then call
    /// [`Self::confirm_injection`].
    pub(crate) fn take_due(&mut self, now: Instant) -> Option<HoldContact> {
        let HoldState::Armed(held) = self.state else {
            return None;
        };
        if now < held.deadline {
            return None;
        }
        self.state = HoldState::AwaitingLift {
            hold: held.hold,
            key: held.key,
        };
        Some(HoldContact {
            hold: held.hold,
            device: held.key.device,
            slot: held.key.slot,
        })
    }

    /// Record whether the production cancellation really produced the one
    /// terminal event for the held contact. The returned event precedes the
    /// cancellation in the caller's action queue.
    pub(crate) fn confirm_injection(&mut self, hold: u64, injected: bool) -> Option<HoldEvent> {
        if !matches!(self.state, HoldState::AwaitingLift { hold: current, .. } if current == hold) {
            return None;
        }
        if injected {
            // One-shot: the recovery tap after the lift must not arm again.
            self.spent = true;
            Some(HoldEvent::Injected { hold })
        } else {
            self.state = HoldState::Idle;
            Some(HoldEvent::Missed { hold })
        }
    }

    pub fn disarm(&mut self) -> Vec<HoldEvent> {
        let mut events = Vec::new();
        match self.state {
            HoldState::Armed(held) => {
                events.push(HoldEvent::Disarmed { hold: held.hold });
            }
            HoldState::AwaitingLift { hold, .. } => {
                events.push(HoldEvent::Aborted { hold });
                self.spent = true;
            }
            HoldState::Idle => {}
        }
        self.state = HoldState::Idle;
        self.pending.clear();
        events
    }

    /// Device removal already cancels its contacts; forget a round on it.
    pub fn forget_device(&mut self, device: DeviceId) -> Vec<HoldEvent> {
        let mut events = Vec::new();
        match self.state {
            HoldState::Armed(held) if held.key.device == device => {
                events.push(HoldEvent::Disarmed { hold: held.hold });
                self.state = HoldState::Idle;
            }
            HoldState::AwaitingLift { hold, key } if key.device == device => {
                events.push(HoldEvent::Aborted { hold });
                self.state = HoldState::Idle;
                self.spent = true;
            }
            _ => {}
        }
        self.pending.retain(|pending| pending.key.device != device);
        events
    }
}

fn distance(a: Point<Pixels>, b: Point<Pixels>) -> f32 {
    let dx = a.x.as_f32() - b.x.as_f32();
    let dy = a.y.as_f32() - b.y.as_f32();
    (dx * dx + dy * dy).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hold::{HoldEvent, clear, observe};
    use gpui::{point, px};
    use std::{cell::RefCell, rc::Rc};

    const A: DeviceId = DeviceId(1);
    const B: DeviceId = DeviceId(2);

    fn sample(
        device: DeviceId,
        slot: i32,
        kind: TouchKind,
        pos: Option<(f32, f32)>,
    ) -> TouchSample {
        TouchSample {
            device,
            slot,
            kind,
            position: pos.map(|(x, y)| point(px(x), px(y))),
        }
    }

    /// Test convenience matching the production handshake: a down is claimed
    /// immediately and its evidence is emitted in order. Tests that need an
    /// unclaimed contact call [`HoldDiagnostic::observe_contact`] directly.
    trait HoldTestExt {
        fn observe(&mut self, sample: TouchSample, now: Instant);
    }

    impl HoldTestExt for HoldDiagnostic {
        fn observe(&mut self, sample: TouchSample, now: Instant) {
            let started = (sample.kind == TouchKind::Down).then_some(TouchId(1));
            let mut events = self.observe_contact(sample, now, started);
            if let Some(touch) = started {
                events.extend(self.claim(touch));
            }
            for event in events {
                crate::hold::emit(event);
            }
        }
    }

    fn phases(events: &[TouchEvent]) -> Vec<(u64, TouchPhase)> {
        events.iter().map(|e| (e.id.0, e.phase)).collect()
    }

    #[test]
    fn contacts_across_devices_and_slots_get_unique_ids() {
        let mut tracker = TouchTracker::default();
        let a0 = tracker.handle(sample(A, 0, TouchKind::Down, Some((1., 2.))));
        let a1 = tracker.handle(sample(A, 1, TouchKind::Down, Some((3., 4.))));
        let b0 = tracker.handle(sample(B, 0, TouchKind::Down, Some((5., 6.))));
        assert_eq!(phases(&a0), [(0, TouchPhase::Started)]);
        assert_eq!(phases(&a1), [(1, TouchPhase::Started)]);
        assert_eq!(phases(&b0), [(2, TouchPhase::Started)]);
        assert_eq!(tracker.active(), 3);
        // A reused slot after a normal lift gets a fresh ID.
        tracker.handle(sample(A, 0, TouchKind::Up, Some((1., 2.))));
        let again = tracker.handle(sample(A, 0, TouchKind::Down, Some((1., 2.))));
        assert_eq!(phases(&again), [(3, TouchPhase::Started)]);
    }

    #[test]
    fn second_contact_cannot_complete_the_first() {
        let mut tracker = TouchTracker::default();
        let first = tracker.handle(sample(A, 0, TouchKind::Down, Some((10., 10.))));
        let second = tracker.handle(sample(A, 1, TouchKind::Down, Some((20., 20.))));
        let second_up = tracker.handle(sample(A, 1, TouchKind::Up, Some((20., 20.))));
        let first_up = tracker.handle(sample(A, 0, TouchKind::Up, Some((10., 10.))));
        assert_eq!(phases(&first), [(0, TouchPhase::Started)]);
        assert_eq!(phases(&second), [(1, TouchPhase::Started)]);
        assert_eq!(phases(&second_up), [(1, TouchPhase::Ended)]);
        assert_eq!(phases(&first_up), [(0, TouchPhase::Ended)]);
        assert_eq!(tracker.active(), 0);
    }

    #[test]
    fn down_on_an_occupied_slot_cancels_the_old_contact_once() {
        let mut tracker = TouchTracker::default();
        tracker.handle(sample(A, 0, TouchKind::Down, Some((1., 1.))));
        let events = tracker.handle(sample(A, 0, TouchKind::Down, Some((2., 2.))));
        assert_eq!(
            phases(&events),
            [(0, TouchPhase::Cancelled), (1, TouchPhase::Started)]
        );
        // The stale contact's late up is discarded, not ended twice.
        assert!(
            tracker
                .handle(sample(A, 0, TouchKind::Up, Some((1., 1.))))
                .len()
                == 1
        );
        assert!(tracker.handle(sample(A, 0, TouchKind::Up, None)).is_empty());
        assert_eq!(tracker.active(), 0);
    }

    #[test]
    fn last_coordinates_are_kept_and_late_events_discarded() {
        let mut tracker = TouchTracker::default();
        tracker.handle(sample(A, 0, TouchKind::Down, Some((1., 2.))));
        let moved = tracker.handle(sample(A, 0, TouchKind::Motion, Some((7., 8.))));
        assert_eq!(moved[0].position, point(px(7.), px(8.)));
        let no_position = tracker.handle(sample(A, 0, TouchKind::Motion, None));
        assert_eq!(no_position[0].position, point(px(7.), px(8.)));
        let up = tracker.handle(sample(A, 0, TouchKind::Up, None));
        assert_eq!(up[0].position, point(px(7.), px(8.)));
        assert_eq!(up[0].phase, TouchPhase::Ended);
        // Late motion and up after the end.
        assert!(
            tracker
                .handle(sample(A, 0, TouchKind::Motion, Some((9., 9.))))
                .is_empty()
        );
        assert!(
            tracker
                .handle(sample(A, 0, TouchKind::Up, Some((9., 9.))))
                .is_empty()
        );
    }

    #[test]
    fn device_removal_cancels_only_its_contacts_exactly_once() {
        let mut tracker = TouchTracker::default();
        tracker.handle(sample(A, 0, TouchKind::Down, Some((1., 1.))));
        tracker.handle(sample(A, 1, TouchKind::Down, Some((2., 2.))));
        tracker.handle(sample(B, 0, TouchKind::Down, Some((3., 3.))));
        let cancelled = tracker.cancel_device(A);
        assert_eq!(
            phases(&cancelled),
            [(0, TouchPhase::Cancelled), (1, TouchPhase::Cancelled)]
        );
        assert_eq!(tracker.active(), 1);
        assert!(tracker.cancel_device(A).is_empty());
        let all = tracker.cancel_all();
        assert_eq!(phases(&all), [(2, TouchPhase::Cancelled)]);
        assert!(tracker.cancel_all().is_empty());
    }

    #[test]
    fn cancel_sample_ends_only_its_slot() {
        let mut tracker = TouchTracker::default();
        tracker.handle(sample(A, 0, TouchKind::Down, Some((1., 1.))));
        tracker.handle(sample(A, 1, TouchKind::Down, Some((2., 2.))));
        let events = tracker.handle(sample(A, 0, TouchKind::Cancel, None));
        assert_eq!(phases(&events), [(0, TouchPhase::Cancelled)]);
        // The other contact of the same device is still alive.
        assert_eq!(tracker.active(), 1);
        assert_eq!(tracker.contact(A, 1), Some(TouchId(1)));
        let late_up = tracker.handle(sample(A, 0, TouchKind::Up, Some((1., 1.))));
        assert!(late_up.is_empty());
        let remaining = tracker.handle(sample(A, 1, TouchKind::Up, None));
        assert_eq!(phases(&remaining), [(1, TouchPhase::Ended)]);
    }

    fn events() -> Rc<RefCell<Vec<HoldEvent>>> {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let sink = seen.clone();
        observe(move |event| sink.borrow_mut().push(event));
        seen
    }

    fn reset_events(seen: &Rc<RefCell<Vec<HoldEvent>>>) {
        clear();
        seen.borrow_mut().clear();
    }

    fn record(events: impl IntoIterator<Item = HoldEvent>) {
        for event in events {
            crate::hold::emit(event);
        }
    }

    #[test]
    fn hold_is_stationary_until_due_and_motion_restarts_it() {
        let seen = events();
        let t0 = Instant::now();
        let mut hold = HoldDiagnostic::new(true);
        hold.observe(sample(A, 0, TouchKind::Down, Some((100., 100.))), t0);
        assert_eq!(hold.deadline(), Some(t0 + HOLD_DELAY));
        assert!(hold.take_due(t0 + HOLD_DELAY / 2).is_none());

        // Jitter inside the still radius keeps the original deadline.
        hold.observe(
            sample(A, 0, TouchKind::Motion, Some((104., 103.))),
            t0 + Duration::from_millis(500),
        );
        assert_eq!(hold.deadline(), Some(t0 + HOLD_DELAY));

        // A real move restarts the hold from the new position and time.
        hold.observe(
            sample(A, 0, TouchKind::Motion, Some((200., 100.))),
            t0 + Duration::from_millis(900),
        );
        let moved = t0 + Duration::from_millis(900);
        assert_eq!(hold.deadline(), Some(moved + HOLD_DELAY));
        assert!(hold.take_due(t0 + HOLD_DELAY).is_none());
        let due = hold.take_due(moved + HOLD_DELAY).expect("due");
        assert_eq!((due.hold, due.device, due.slot), (1, A, 0));
        // The one-shot deadline is consumed exactly once and the round is no
        // longer armed while it waits for the physical up.
        assert!(hold.take_due(moved + HOLD_DELAY).is_none());
        assert_eq!(hold.deadline(), None);
        assert_eq!(*seen.borrow(), [HoldEvent::Armed { hold: 1 }]);
        reset_events(&seen);
        assert!(seen.borrow().is_empty());
    }

    #[test]
    fn hold_disarms_on_early_release_and_never_cancels_afterwards() {
        let seen = events();
        let t0 = Instant::now();
        let mut hold = HoldDiagnostic::new(true);
        hold.observe(sample(A, 0, TouchKind::Down, Some((1., 1.))), t0);
        hold.observe(
            sample(A, 0, TouchKind::Up, Some((1., 1.))),
            t0 + Duration::from_millis(400),
        );
        assert_eq!(hold.deadline(), None);
        assert!(hold.take_due(t0 + HOLD_DELAY * 2).is_none());
        // A late motion or duplicate up from the old contact cannot re-arm it.
        hold.observe(
            sample(A, 0, TouchKind::Motion, Some((50., 50.))),
            t0 + HOLD_DELAY,
        );
        hold.observe(
            sample(A, 0, TouchKind::Up, Some((50., 50.))),
            t0 + HOLD_DELAY,
        );
        assert_eq!(hold.deadline(), None);
        assert_eq!(
            *seen.borrow(),
            [
                HoldEvent::Armed { hold: 1 },
                HoldEvent::Disarmed { hold: 1 }
            ]
        );
        reset_events(&seen);
    }

    #[test]
    fn hold_ignores_a_second_contact_and_forgets_a_removed_device() {
        let seen = events();
        let t0 = Instant::now();
        let mut hold = HoldDiagnostic::new(true);
        hold.observe(sample(A, 0, TouchKind::Down, Some((1., 1.))), t0);
        hold.observe(
            sample(B, 0, TouchKind::Down, Some((9., 9.))),
            t0 + Duration::from_millis(100),
        );
        // Still the first contact's deadline.
        assert_eq!(hold.deadline(), Some(t0 + HOLD_DELAY));
        hold.forget_device(B);
        assert_eq!(hold.deadline(), Some(t0 + HOLD_DELAY));
        record(hold.forget_device(A));
        assert_eq!(hold.deadline(), None);
        assert_eq!(
            *seen.borrow(),
            [
                HoldEvent::Armed { hold: 1 },
                HoldEvent::Disarmed { hold: 1 }
            ]
        );
        reset_events(&seen);
    }

    #[test]
    fn disabled_hold_never_arms() {
        let seen = events();
        let t0 = Instant::now();
        let mut hold = HoldDiagnostic::new(false);
        hold.observe(sample(A, 0, TouchKind::Down, Some((1., 1.))), t0);
        assert_eq!(hold.deadline(), None);
        assert!(hold.take_due(t0 + HOLD_DELAY * 2).is_none());
        assert!(seen.borrow().is_empty());
        reset_events(&seen);
    }

    #[test]
    fn injection_targets_only_the_held_contact_and_tracks_its_physical_up() {
        let seen = events();
        let t0 = Instant::now();
        let mut tracker = TouchTracker::default();
        let mut hold = HoldDiagnostic::new(true);
        let first = tracker.handle(sample(A, 0, TouchKind::Down, Some((5., 5.))))[0].id;
        let second = tracker.handle(sample(B, 0, TouchKind::Down, Some((9., 9.))))[0].id;
        hold.observe(sample(A, 0, TouchKind::Down, Some((5., 5.))), t0);
        let due = hold.take_due(t0 + HOLD_DELAY).expect("due");
        let cancelled = tracker.cancel_contact(due.device, due.slot);
        assert_eq!(phases(&cancelled), [(first.0, TouchPhase::Cancelled)]);
        record(hold.confirm_injection(due.hold, true));

        // The second contact is untouched by the hold.
        assert_eq!(tracker.active(), 1);
        assert_eq!(tracker.contact(B, 0), Some(second));

        // The stale physical up is consumed by the diagnostic, not GPUI.
        assert!(
            tracker
                .handle(sample(A, 0, TouchKind::Up, Some((5., 5.))))
                .is_empty()
        );
        hold.observe(sample(A, 0, TouchKind::Up, Some((5., 5.))), t0 + HOLD_DELAY);
        assert_eq!(hold.deadline(), None);
        assert!(hold.take_due(t0 + HOLD_DELAY * 2).is_none());

        // The surviving second contact still ends normally.
        let ended = tracker.handle(sample(B, 0, TouchKind::Up, Some((9., 9.))));
        assert_eq!(phases(&ended), [(second.0, TouchPhase::Ended)]);

        assert_eq!(
            *seen.borrow(),
            [
                HoldEvent::Armed { hold: 1 },
                HoldEvent::Injected { hold: 1 },
                HoldEvent::Lifted { hold: 1 },
            ]
        );
        reset_events(&seen);
    }

    #[test]
    fn a_missed_injection_cannot_be_reused_and_a_new_round_needs_a_new_arm() {
        let seen = events();
        let t0 = Instant::now();
        let mut tracker = TouchTracker::default();
        let mut hold = HoldDiagnostic::new(true);
        tracker.handle(sample(A, 0, TouchKind::Down, Some((5., 5.))));
        hold.observe(sample(A, 0, TouchKind::Down, Some((5., 5.))), t0);
        let due = hold.take_due(t0 + HOLD_DELAY).expect("due");
        // Simulate the tracker having lost the contact before injection.
        tracker.handle(sample(A, 0, TouchKind::Up, Some((5., 5.))));
        assert!(tracker.cancel_contact(due.device, due.slot).is_empty());
        record(hold.confirm_injection(due.hold, false));
        assert!(hold.take_due(t0 + HOLD_DELAY * 2).is_none());

        hold.observe(
            sample(A, 0, TouchKind::Down, Some((5., 5.))),
            t0 + HOLD_DELAY * 2,
        );
        let next = hold.take_due(t0 + HOLD_DELAY * 3).expect("new round");
        assert!(next.hold > due.hold);

        assert_eq!(
            *seen.borrow(),
            [
                HoldEvent::Armed { hold: 1 },
                HoldEvent::Missed { hold: 1 },
                HoldEvent::Armed { hold: 2 },
            ]
        );
        reset_events(&seen);
    }

    #[test]
    fn a_new_contact_before_the_physical_up_cannot_inherit_the_round() {
        let seen = events();
        let t0 = Instant::now();
        let mut hold = HoldDiagnostic::new(true);
        hold.observe(sample(A, 0, TouchKind::Down, Some((5., 5.))), t0);
        let due = hold.take_due(t0 + HOLD_DELAY).expect("due");
        record(hold.confirm_injection(due.hold, true));

        // A second device goes down before the original up. It must not arm a
        // new round or receive a cancel from the old one.
        hold.observe(
            sample(B, 0, TouchKind::Down, Some((9., 9.))),
            t0 + HOLD_DELAY,
        );
        assert_eq!(hold.deadline(), None);

        // The original up completes the round; the diagnostic is one-shot,
        // so even a later claimed down cannot arm again.
        hold.observe(sample(A, 0, TouchKind::Up, Some((5., 5.))), t0 + HOLD_DELAY);
        hold.observe(sample(B, 0, TouchKind::Up, Some((9., 9.))), t0 + HOLD_DELAY);
        hold.observe(
            sample(A, 1, TouchKind::Down, Some((1., 1.))),
            t0 + HOLD_DELAY,
        );
        assert_eq!(hold.deadline(), None);

        assert_eq!(
            *seen.borrow(),
            [
                HoldEvent::Armed { hold: 1 },
                HoldEvent::Injected { hold: 1 },
                HoldEvent::Lifted { hold: 1 },
            ]
        );
        reset_events(&seen);
    }

    #[test]
    fn production_cancel_path_is_terminal_and_the_next_contact_is_fresh() {
        let t0 = Instant::now();
        let mut tracker = TouchTracker::default();
        let mut hold = HoldDiagnostic::new(true);
        let down = tracker.handle(sample(A, 0, TouchKind::Down, Some((5., 5.))));
        hold.observe(sample(A, 0, TouchKind::Down, Some((5., 5.))), t0);
        let first = down[0].id;
        let due = hold.take_due(t0 + HOLD_DELAY).expect("due");

        // This is the same production tracker path the hold uses.
        let cancelled = tracker.cancel_contact(due.device, due.slot);
        assert_eq!(phases(&cancelled), [(first.0, TouchPhase::Cancelled)]);
        record(hold.confirm_injection(due.hold, true));
        // Stale motion and up for the cancelled contact are discarded by GPUI.
        assert!(
            tracker
                .handle(sample(A, 0, TouchKind::Motion, Some((6., 5.))))
                .is_empty()
        );
        assert!(
            tracker
                .handle(sample(A, 0, TouchKind::Up, Some((6., 5.))))
                .is_empty()
        );
        hold.observe(sample(A, 0, TouchKind::Up, Some((6., 5.))), t0 + HOLD_DELAY);
        assert!(tracker.cancel_all().is_empty());

        // A new contact gets a fresh id and can end normally.
        let again = tracker.handle(sample(A, 0, TouchKind::Down, Some((5., 5.))));
        assert!(again[0].id > first);
        let ended = tracker.handle(sample(A, 0, TouchKind::Up, Some((5., 5.))));
        assert_eq!(ended[0].phase, TouchPhase::Ended);
        assert_eq!(ended[0].id, again[0].id);
    }

    #[test]
    fn unrelated_contact_cannot_move_or_lift_the_hold() {
        let t0 = Instant::now();
        let mut hold = HoldDiagnostic::new(true);
        hold.observe(sample(A, 0, TouchKind::Down, Some((10., 10.))), t0);
        let deadline = hold.deadline().expect("claimed contact armed");

        // A second finger on another slot is never the held contact.
        assert!(
            hold.observe_contact(
                sample(B, 0, TouchKind::Down, Some((90., 90.))),
                t0 + Duration::from_millis(100),
                Some(TouchId(2)),
            )
            .is_empty()
        );
        assert!(
            hold.observe_contact(
                sample(B, 0, TouchKind::Motion, Some((200., 200.))),
                t0 + Duration::from_millis(200),
                None,
            )
            .is_empty()
        );
        // Its up must not disarm the first hold either.
        assert!(
            hold.observe_contact(
                sample(B, 0, TouchKind::Up, Some((90., 90.))),
                t0 + Duration::from_millis(300),
                None,
            )
            .is_empty()
        );
        assert_eq!(hold.deadline(), Some(deadline));

        // Only the matching device and slot ends it.
        let disarmed = hold.observe_contact(
            sample(A, 0, TouchKind::Up, Some((10., 10.))),
            t0 + Duration::from_millis(400),
            None,
        );
        assert_eq!(disarmed, [HoldEvent::Disarmed { hold: 1 }]);
        assert_eq!(hold.deadline(), None);
    }

    #[test]
    fn an_unclaimed_contact_never_arms() {
        let t0 = Instant::now();
        let mut hold = HoldDiagnostic::new(true);
        // The raw down is parked, not armed, until the widget claims it.
        assert!(
            hold.observe_contact(
                sample(A, 0, TouchKind::Down, Some((10., 10.))),
                t0,
                Some(TouchId(7)),
            )
            .is_empty()
        );
        assert_eq!(hold.deadline(), None);
        assert!(hold.take_due(t0 + HOLD_DELAY * 3).is_none());
        // A claim for a contact that was never parked does nothing.
        assert!(hold.claim(TouchId(8)).is_none());
    }

    #[test]
    fn a_long_press_during_recovery_never_arms_again() {
        let t0 = Instant::now();
        let mut hold = HoldDiagnostic::new(true);
        hold.observe(sample(A, 0, TouchKind::Down, Some((5., 5.))), t0);
        let due = hold.take_due(t0 + HOLD_DELAY).expect("due");
        record(hold.confirm_injection(due.hold, true));
        hold.observe(sample(A, 0, TouchKind::Up, Some((5., 5.))), t0 + HOLD_DELAY);
        assert_eq!(hold.deadline(), None);

        // The recovery tap is held well past the delay: no new round may arm.
        hold.observe_contact(
            sample(A, 0, TouchKind::Down, Some((5., 5.))),
            t0 + Duration::from_millis(2_500),
            Some(TouchId(9)),
        );
        hold.observe_contact(
            sample(A, 0, TouchKind::Motion, Some((5., 5.))),
            t0 + Duration::from_secs(5),
            None,
        );
        assert!(hold.claim(TouchId(9)).is_none());
        assert_eq!(hold.deadline(), None);
        assert!(hold.take_due(t0 + Duration::from_secs(10)).is_none());
    }
}
