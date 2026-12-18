//! Deterministic GPUI recognizer check for the held-cancellation diagnostic.
//!
//! The KMS backend delivers `TouchPhase::Cancelled` through the ordinary
//! `PlatformInput::Touch` path. This test pins the GPUI side of that contract:
//! a claimed touch drag receives one terminal `Cancelled`, later motion/up for
//! the dead contact is ignored, and the next contact is recognized freshly.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use gpui::{
    Context, DispatchPhase, HitboxBehavior, IntoElement, ParentElement, Render, Styled,
    TestAppContext, TestDispatcher, TouchDragEvent, TouchEvent, TouchId, TouchPhase, Window,
    canvas, div, point, px, size,
};

struct TouchProbe {
    phases: Rc<RefCell<Vec<TouchPhase>>>,
    claimed: Rc<Cell<u32>>,
}

impl Render for TouchProbe {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let phases = self.phases.clone();
        let claimed = self.claimed.clone();
        div().size_full().child(
            canvas(
                |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
                move |_bounds, hitbox, window, _cx| {
                    window.on_mouse_event(
                        move |event: &TouchDragEvent, phase, window, _cx: &mut gpui::App| {
                            if phase != DispatchPhase::Bubble {
                                return;
                            }
                            phases.borrow_mut().push(event.phase);
                            if event.phase == TouchPhase::Started && hitbox.is_hovered(window) {
                                claimed.set(claimed.get() + 1);
                                window.prevent_default();
                            }
                        },
                    );
                },
            )
            .size_full(),
        )
    }
}

fn touch(id: u64, phase: TouchPhase, x: f32, y: f32) -> TouchEvent {
    TouchEvent {
        id: TouchId(id),
        phase,
        position: point(px(x), px(y)),
        ..Default::default()
    }
}

#[test]
fn cancelled_claimed_drag_is_terminal_and_the_next_contact_is_fresh() {
    let mut app = TestAppContext::build(TestDispatcher::new(0), None);
    let phases = Rc::new(RefCell::new(Vec::new()));
    let claimed = Rc::new(Cell::new(0));
    let (_probe, cx) = app.add_window_view(|_, _| TouchProbe {
        phases: phases.clone(),
        claimed: claimed.clone(),
    });
    cx.simulate_resize(size(px(400.), px(400.)));
    cx.update(|window, cx| window.draw(cx).clear(cx));

    let centre = (200., 200.);
    cx.simulate_event(touch(7, TouchPhase::Started, centre.0, centre.1));
    assert_eq!(claimed.get(), 1);
    assert_eq!(*phases.borrow(), [TouchPhase::Started]);

    cx.simulate_event(touch(7, TouchPhase::Moved, 210., 200.));
    cx.simulate_event(touch(7, TouchPhase::Cancelled, 210., 200.));
    assert_eq!(
        *phases.borrow(),
        [
            TouchPhase::Started,
            TouchPhase::Moved,
            TouchPhase::Cancelled
        ]
    );

    // The cancelled contact is dead: a late move or up must not reach the
    // widget or activate it.
    cx.simulate_event(touch(7, TouchPhase::Moved, 220., 200.));
    cx.simulate_event(touch(7, TouchPhase::Ended, 220., 200.));
    assert_eq!(
        *phases.borrow(),
        [
            TouchPhase::Started,
            TouchPhase::Moved,
            TouchPhase::Cancelled
        ]
    );
    assert_eq!(claimed.get(), 1);

    // A new contact has a fresh id and is recognized independently.
    cx.simulate_event(touch(8, TouchPhase::Started, centre.0, centre.1));
    assert_eq!(claimed.get(), 2);
    cx.simulate_event(touch(8, TouchPhase::Ended, centre.0, centre.1));
    assert_eq!(
        *phases.borrow(),
        [
            TouchPhase::Started,
            TouchPhase::Moved,
            TouchPhase::Cancelled,
            TouchPhase::Started,
            TouchPhase::Ended,
        ]
    );
}
