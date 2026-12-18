//! Connects the libinput frontend to the GPUI window and to seat transitions.
//!
//! The bridge keeps only weak references in callbacks: the platform owns the
//! input context, and the window owns the callbacks that consume its events.

use crate::{
    KmsOptions,
    input::{Input, InputConfig, InputMapping, InputSink, VtSwitchCallback},
    recovery::InputTransition,
    seat::Session,
    window::WindowEvents,
};
use anyhow::Result;
use calloop::LoopHandle;
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

/// Owns the libinput context for one seat. Kept by the platform so its calloop
/// source and device leases are released before the renderer and session.
pub(crate) struct InputBridge {
    input: Rc<RefCell<Option<Input>>>,
}

/// The subset of [`Input`] needed by a seat transition.
///
/// A small trait keeps the transition testable without opening libinput or
/// libseat.
trait SeatInput {
    fn suspend(&mut self);
    fn resume(&mut self) -> Result<()>;
}

impl SeatInput for Input {
    fn suspend(&mut self) {
        Input::suspend(self);
    }
    fn resume(&mut self) -> Result<()> {
        Input::resume(self)
    }
}

impl InputBridge {
    /// Open libinput on the seat and install the seat-transition callback.
    /// Geometry is the selected scan-out mode and GPUI scale; rotation is the
    /// identity because this backend requires an unrotated display plane.
    pub(crate) fn open(
        session: &Session,
        handle: &LoopHandle<'static, ()>,
        mapping: InputMapping,
        options: &KmsOptions,
        events: &Rc<WindowEvents>,
    ) -> Result<Self> {
        let sink: Rc<RefCell<dyn InputSink>> = Rc::new(RefCell::new(BridgeSink {
            events: Rc::downgrade(events),
        }));
        let vt: Option<VtSwitchCallback> = options.vt_switch.then(|| {
            let session = session.clone();
            Rc::new(move |vt| session.switch_session(vt)) as VtSwitchCallback
        });
        let input = Input::open(
            session,
            handle,
            InputConfig {
                mapping,
                keyboard: options.keyboard.clone(),
                vt_switch: options.vt_switch,
                // Opt-in stationary touch cancellation diagnostic. Off by
                // default, so ordinary app and manual example behavior is
                // unchanged.
                verify_hold: std::env::var("GPUI_KMS_VERIFY_HOLD").as_deref() == Ok("1"),
            },
            sink,
            vt,
            events.first_touch.clone(),
        )?;
        let input = Rc::new(RefCell::new(Some(input)));
        install_session(events, Rc::downgrade(&input));
        Ok(Self { input })
    }
}

impl Drop for InputBridge {
    fn drop(&mut self) {
        // Release the calloop source and device leases here rather than in an
        // arbitrary later field drop. Drop after the borrow ends: libinput
        // shutdown delivers final events that may re-enter the bridge.
        let input = self.input.borrow_mut().take();
        drop(input);
    }
}

struct BridgeSink {
    events: Weak<WindowEvents>,
}

impl InputSink for BridgeSink {
    fn handle_input(&mut self, input: gpui::PlatformInput) {
        if let Some(events) = self.events.upgrade() {
            events.deliver_input(input);
        }
    }

    fn handle_preedit(&mut self, text: Option<&str>) {
        if let Some(events) = self.events.upgrade() {
            events.deliver_preedit(text);
        }
    }
}

fn install_session<T: SeatInput + 'static>(
    events: &Rc<WindowEvents>,
    input: Weak<RefCell<Option<T>>>,
) {
    let window = Rc::downgrade(events);
    events
        .input_session
        .replace(Some(Box::new(move |transition| {
            let Some(input) = input.upgrade() else {
                // The platform is already tearing down.
                return Ok(());
            };
            let result = transition_input(&input, transition);
            if transition == InputTransition::CancelAndSuspend
                && let Some(events) = window.upgrade()
            {
                // Do not leave composition marked across a seat suspension,
                // even when the keyboard had no pending pre-edit to reset.
                events.clear_preedit();
            }
            result
        })));
}

/// Run one transition without holding a `RefCell` borrow across libinput:
/// suspension delivers cancellation events and resume can re-add devices.
fn transition_input<T: SeatInput>(
    input: &RefCell<Option<T>>,
    transition: InputTransition,
) -> Result<()> {
    let mut taken = input.borrow_mut().take();
    let Some(value) = taken.as_mut() else {
        // A transition requested from inside another one is ignored; the
        // outer call restores the input context when it finishes.
        return Ok(());
    };
    let result = match transition {
        InputTransition::CancelAndSuspend => {
            value.suspend();
            Ok(())
        }
        InputTransition::Resume => value.resume(),
    };
    let mut slot = input.borrow_mut();
    if slot.is_none() {
        *slot = taken;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{InputMapping, Rotation};
    use gpui::{Modifiers, MouseMoveEvent, PlatformInput, point, px};
    use std::cell::Cell;

    fn events() -> Rc<WindowEvents> {
        Rc::new(WindowEvents::default())
    }

    fn sink(events: &Rc<WindowEvents>) -> Rc<RefCell<dyn InputSink>> {
        Rc::new(RefCell::new(BridgeSink {
            events: Rc::downgrade(events),
        }))
    }

    fn mouse_move(x: f32, y: f32) -> PlatformInput {
        PlatformInput::MouseMove(MouseMoveEvent {
            position: point(px(x), px(y)),
            pressed_button: None,
            modifiers: Modifiers::default(),
        })
    }

    #[test]
    fn synthetic_input_updates_window_state_then_delivers_once() {
        let events = events();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let observed = seen.clone();
        let weak = Rc::downgrade(&events);
        events.input.replace(Some(Box::new(move |input| {
            let events = weak.upgrade().unwrap();
            // The callback runs without an outstanding input borrow, so the
            // window can be queried or reconfigured from inside dispatch.
            assert!(events.input.try_borrow_mut().is_ok());
            observed.borrow_mut().push((
                input.kind_name(),
                events.position.get(),
                events.hovered.get(),
            ));
            gpui::DispatchEventResult::default()
        })));

        let sink = sink(&events);
        sink.borrow_mut().handle_input(mouse_move(12., 34.));
        sink.borrow_mut()
            .handle_input(PlatformInput::ModifiersChanged(
                gpui::ModifiersChangedEvent {
                    modifiers: Modifiers {
                        shift: true,
                        ..Default::default()
                    },
                    capslock: gpui::Capslock { on: true },
                },
            ));
        assert!(events.modifiers.get().shift);
        assert_eq!(events.capslock.get(), gpui::Capslock { on: true });
        assert_eq!(
            *seen.borrow(),
            [
                ("mouse_move", point(px(12.), px(34.)), true),
                ("modifiers_changed", point(px(12.), px(34.)), true),
            ]
        );
    }

    #[test]
    fn reentrant_delivery_is_ignored_and_the_callback_is_restored() {
        let events = events();
        let count = Rc::new(Cell::new(0));
        let calls = count.clone();
        let weak = Rc::downgrade(&events);
        events.input.replace(Some(Box::new(move |_| {
            calls.set(calls.get() + 1);
            if let Some(events) = weak.upgrade() {
                // The outer dispatch took this callback, so this cannot nest
                // another GPUI callback or alias its RefCell.
                events.deliver_input(mouse_move(1., 1.));
            }
            gpui::DispatchEventResult::default()
        })));
        events.deliver_input(mouse_move(2., 2.));
        assert_eq!(count.get(), 1);
        assert!(events.input.borrow().is_some());
        // The nested event updated the queryable snapshot but was not
        // delivered a second time through the taken callback.
        assert_eq!(events.position.get(), point(px(1.), px(1.)));
    }

    #[test]
    fn sink_holds_no_strong_reference_to_the_window() {
        let events = events();
        let sink = sink(&events);
        assert_eq!(Rc::strong_count(&events), 1);
        drop(events);
        // Delivery after the window is gone is a no-op, not a leak or panic.
        sink.borrow_mut().handle_input(mouse_move(3., 4.));
        sink.borrow_mut().handle_preedit(Some("compose"));
    }

    #[derive(Default)]
    struct FakeInput {
        trace: Rc<RefCell<Vec<&'static str>>>,
        fail_resume: bool,
    }

    impl SeatInput for FakeInput {
        fn suspend(&mut self) {
            self.trace.borrow_mut().push("suspend");
        }
        fn resume(&mut self) -> Result<()> {
            self.trace.borrow_mut().push("resume");
            anyhow::ensure!(!self.fail_resume, "injected resume failure");
            Ok(())
        }
    }

    #[test]
    fn seat_transitions_suspend_then_resume_and_survive_teardown() {
        let events = events();
        let trace = Rc::new(RefCell::new(Vec::new()));
        let input = Rc::new(RefCell::new(Some(FakeInput {
            trace: trace.clone(),
            fail_resume: false,
        })));
        install_session(&events, Rc::downgrade(&input));
        let mut callback = events.input_session.borrow_mut().take().unwrap();
        callback(InputTransition::CancelAndSuspend).unwrap();
        callback(InputTransition::Resume).unwrap();
        assert_eq!(*trace.borrow(), ["suspend", "resume"]);
        drop(input);
        // The callback only holds the platform weakly.
        callback(InputTransition::Resume).unwrap();
        assert_eq!(*trace.borrow(), ["suspend", "resume"]);
    }

    #[test]
    fn failed_resume_keeps_the_input_context_for_cleanup() {
        let events = events();
        let input = Rc::new(RefCell::new(Some(FakeInput {
            trace: Rc::new(RefCell::new(Vec::new())),
            fail_resume: true,
        })));
        install_session(&events, Rc::downgrade(&input));
        let mut callback = events.input_session.borrow_mut().take().unwrap();
        callback(InputTransition::CancelAndSuspend).unwrap();
        assert!(callback(InputTransition::Resume).is_err());
        assert!(input.borrow().is_some());
    }

    #[test]
    fn mapping_uses_selected_native_mode_with_identity_rotation() {
        let mapping = InputMapping::new(1920., 1080., 2., Rotation::None).unwrap();
        assert_eq!(mapping.logical_size(), (960., 540.));
        assert_eq!(mapping.rotation(), Rotation::None);
        assert_eq!(mapping.width(), 1920.);
    }
}
