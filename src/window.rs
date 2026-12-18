//! GPUI owns the window. The loop and input sources can retain weak references
//! to WindowEvents without extending the renderer or seat lifetime.
use crate::{
    event_loop::FramePacer, input::first_touch::FirstTouch, recovery::InputTransition,
    render::RenderTarget,
};
use futures::channel::oneshot;
use gpui::{
    AnyWindowHandle, Bounds, Capslock, DispatchEventResult, GpuSpecs, Modifiers, MouseButton,
    Pixels, PlatformAtlas, PlatformDisplay, PlatformInput, PlatformInputHandler, PlatformWindow,
    Point, PromptButton, PromptLevel, RequestFrameOptions, Scene, Size, TouchId, TouchPhase,
    WindowAppearance, WindowBackgroundAppearance, WindowBounds, WindowControlArea,
    WindowVisibility,
};
use raw_window_handle::{
    DisplayHandle, DrmDisplayHandle, DrmWindowHandle, HandleError, HasDisplayHandle,
    HasWindowHandle, WindowHandle as RawWindow,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    ops::Range,
    os::fd::{AsFd, AsRawFd},
    rc::Rc,
    sync::Arc,
    time::Instant,
};

type Callback<T> = RefCell<Option<Box<dyn FnMut(T)>>>;
type InputSession = Box<dyn FnMut(InputTransition) -> anyhow::Result<()>>;
type InputHandler = Box<dyn FnMut(PlatformInput) -> DispatchEventResult>;
type ResizeHandler = Box<dyn FnMut(Size<Pixels>, f32)>;
type HitTest = Box<dyn FnMut() -> Option<WindowControlArea>>;

/// The focused-text operations the window needs. A trait keeps commit and
/// composition decisions testable without a live GPUI application.
trait TextInput {
    fn marked_text_range(&mut self) -> Option<Range<usize>>;
    fn replace_text_in_range(&mut self, range: Option<Range<usize>>, text: &str);
    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
    );
    fn unmark_text(&mut self);
}

impl TextInput for PlatformInputHandler {
    fn marked_text_range(&mut self) -> Option<Range<usize>> {
        PlatformInputHandler::marked_text_range(self)
    }
    fn replace_text_in_range(&mut self, range: Option<Range<usize>>, text: &str) {
        PlatformInputHandler::replace_text_in_range(self, range, text);
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
    ) {
        PlatformInputHandler::replace_and_mark_text_in_range(self, range, text, selected);
    }
    fn unmark_text(&mut self) {
        PlatformInputHandler::unmark_text(self);
    }
}

/// Shared one-window guard, separate from presentation ownership so an early
/// window removal cannot release the renderer before input cleanup.
#[derive(Clone, Default)]
pub(crate) struct WindowGuard(Rc<Cell<bool>>);

impl WindowGuard {
    /// Claim the window slot. Returns false when one is already open.
    pub(crate) fn acquire(&self) -> bool {
        !self.0.replace(true)
    }
    pub(crate) fn release(&self) {
        self.0.set(false);
    }
}

/// Update the snapshot before dispatching input. Keep callbacks separate
/// from query state because GPUI can query the window during dispatch.
#[derive(Default)]
pub(crate) struct WindowEvents {
    pub first_touch: Option<Rc<FirstTouch>>,
    pub handle: Cell<Option<AnyWindowHandle>>,
    pub active: Cell<bool>,
    pub suspended: Cell<bool>,
    /// Installed with the libinput event sources. Called on the main
    /// thread outside libseat dispatch, including before GPUI shutdown.
    pub input_session: RefCell<Option<InputSession>>,
    pub hovered: Cell<bool>,
    pub position: Cell<Point<Pixels>>,
    pub modifiers: Cell<Modifiers>,
    pub capslock: Cell<Capslock>,
    pub input: RefCell<Option<InputHandler>>,
    /// The focused GPUI text handler, shared with the input bridge for IME
    /// pre-edit and commit. Kept beside the callbacks so the window does not
    /// need a second owner for it.
    pub ime: RefCell<Option<PlatformInputHandler>>,
    /// Touches whose start GPUI actually received. Motion or a release for
    /// any other touch is an orphan from before `on_input` was installed.
    touches: RefCell<HashSet<TouchId>>,
    /// Mouse buttons whose press GPUI actually received.
    buttons: RefCell<HashSet<MouseButton>>,
    pub frame: Callback<RequestFrameOptions>,
    pub active_changed: Callback<bool>,
    pub visibility_changed: Callback<WindowVisibility>,
    pub hover_changed: Callback<bool>,
    resize: RefCell<Option<ResizeHandler>>,
    moved: RefCell<Option<Box<dyn FnMut()>>>,
    display_changed: RefCell<Option<Box<dyn FnMut()>>>,
    should_close: RefCell<Option<Box<dyn FnMut() -> bool>>>,
    hit_test: RefCell<Option<HitTest>>,
    close: RefCell<Option<Box<dyn FnOnce()>>>,
    appearance_changed: RefCell<Option<Box<dyn FnMut()>>>,
}

fn notify<T>(slot: &Callback<T>, value: T) {
    // Do not hold a RefCell borrow while GPUI runs: the callback may query or
    // replace the same slot synchronously.
    let callback = slot.borrow_mut().take();
    if let Some(mut callback) = callback {
        callback(value);
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(callback);
        }
    }
}

impl WindowEvents {
    pub(crate) fn new() -> Self {
        Self {
            first_touch: FirstTouch::from_env(),
            ..Self::default()
        }
    }

    /// Track the state GPUI can query from the window before dispatching one
    /// input. The input callback is taken out for the call, so a reentrant
    /// dispatch cannot alias a `RefCell` borrow or deliver the same event twice.
    ///
    /// Returns the callback's [`DispatchEventResult`]. A printable key that no
    /// callback consumed is committed to the focused text input, as
    /// `gpui_platform_linux` does for Wayland.
    pub(crate) fn deliver_input(&self, input: PlatformInput) -> DispatchEventResult {
        self.track(&input);
        let mut handler = self.input.borrow_mut().take();
        // GPUI may not have installed on_input yet when a contact begins. Its
        // later motion and release have no owner and must not be replayed once
        // the callback appears.
        if !self.admit_contact(&input, handler.is_some()) {
            self.restore_input(handler);
            return DispatchEventResult::default();
        }
        let result = match handler.as_mut() {
            Some(handler) => {
                if let (Some(trace), PlatformInput::Touch(event)) = (&self.first_touch, &input) {
                    trace.delivering(event);
                }
                handler(input.clone())
            }
            // No callback is the same as an unconsumed event: text can still be
            // committed if a focused input handler exists.
            None => DispatchEventResult {
                propagate: true,
                default_prevented: false,
            },
        };
        self.restore_input(handler);
        self.commit_text(&input, result.propagate);
        result
    }

    fn restore_input(&self, handler: Option<InputHandler>) {
        let Some(handler) = handler else {
            return;
        };
        let mut slot = self.input.borrow_mut();
        if slot.is_none() {
            *slot = Some(handler);
        }
    }

    /// Whether this event may be forwarded. Only contacts whose start GPUI
    /// received are tracked; a release removes one, and an orphan release or
    /// drag is dropped.
    fn admit_contact(&self, input: &PlatformInput, deliverable: bool) -> bool {
        match input {
            PlatformInput::Touch(event) => {
                let mut contacts = self.touches.borrow_mut();
                match event.phase {
                    TouchPhase::Started => {
                        if deliverable {
                            contacts.insert(event.id);
                        }
                        deliverable
                    }
                    TouchPhase::Moved => contacts.contains(&event.id),
                    TouchPhase::Ended | TouchPhase::Cancelled => contacts.remove(&event.id),
                }
            }
            PlatformInput::MouseDown(event) => {
                if !deliverable {
                    return false;
                }
                self.buttons.borrow_mut().insert(event.button);
                true
            }
            PlatformInput::MouseUp(event) => self.buttons.borrow_mut().remove(&event.button),
            PlatformInput::MouseMove(event) => event
                .pressed_button
                .is_none_or(|button| self.buttons.borrow().contains(&button)),
            _ => true,
        }
    }

    fn track(&self, input: &PlatformInput) {
        let hovered = match input {
            PlatformInput::MouseMove(event) => {
                self.position.set(event.position);
                Some(true)
            }
            PlatformInput::MouseDown(event) => {
                self.position.set(event.position);
                Some(true)
            }
            PlatformInput::MouseUp(event) => {
                self.position.set(event.position);
                Some(true)
            }
            PlatformInput::Scroll(event) => {
                self.position.set(event.position);
                Some(true)
            }
            PlatformInput::MouseExited(_) => Some(false),
            PlatformInput::Touch(event) => {
                self.position.set(event.position);
                Some(matches!(
                    event.phase,
                    gpui::TouchPhase::Started | gpui::TouchPhase::Moved
                ))
            }
            PlatformInput::ModifiersChanged(event) => {
                self.modifiers.set(event.modifiers);
                self.capslock.set(event.capslock);
                None
            }
            // Modifier changes arrive as their own event; keep the snapshot
            // current for key events that carry a keystroke directly.
            PlatformInput::KeyDown(event) => {
                self.modifiers.set(event.keystroke.modifiers);
                None
            }
            PlatformInput::KeyUp(event) => {
                self.modifiers.set(event.keystroke.modifiers);
                None
            }
            _ => None,
        };
        if let Some(hovered) = hovered
            && self.hovered.replace(hovered) != hovered
        {
            notify(&self.hover_changed, hovered);
        }
    }

    fn commit_text(&self, input: &PlatformInput, propagate: bool) {
        if !propagate {
            return;
        }
        let handler = self.ime.borrow_mut().take();
        let Some(mut handler) = handler else {
            return;
        };
        commit_unconsumed_text(&mut handler, input, propagate);
        let mut slot = self.ime.borrow_mut();
        if slot.is_none() {
            *slot = Some(handler);
        }
    }

    /// Forward composed pre-edit text through the focused GPUI input handler.
    /// GPUI 0.3.0 exposes marked-text replacement but no platform IME protocol,
    /// so this is the full extent of native composition available.
    pub(crate) fn deliver_preedit(&self, text: Option<&str>) {
        let handler = self.ime.borrow_mut().take();
        let Some(mut handler) = handler else {
            return;
        };
        apply_preedit(&mut handler, text);
        let mut slot = self.ime.borrow_mut();
        if slot.is_none() {
            *slot = Some(handler);
        }
    }

    /// A seat transition ends any composition: remove its marked text so a
    /// suspended input device cannot leave pre-edit behind.
    pub(crate) fn clear_preedit(&self) {
        self.deliver_preedit(None);
    }
}

/// Commit a printable key only when GPUI did not consume it. Modifiers beyond
/// shift mean a shortcut, and a composed key replaces its marked range instead
/// of being inserted again at the caret.
fn commit_unconsumed_text(
    handler: &mut impl TextInput,
    input: &PlatformInput,
    propagate: bool,
) -> bool {
    if !propagate {
        return false;
    }
    let PlatformInput::KeyDown(event) = input else {
        return false;
    };
    if !event.keystroke.modifiers.is_subset_of(&Modifiers::shift()) {
        return false;
    }
    let Some(text) = event
        .keystroke
        .key_char
        .as_deref()
        .filter(|text| !text.is_empty())
    else {
        return false;
    };
    match handler.marked_text_range() {
        Some(range) => {
            handler.replace_text_in_range(Some(range), text);
            handler.unmark_text();
        }
        None => handler.replace_text_in_range(None, text),
    }
    true
}

fn apply_preedit(handler: &mut impl TextInput, text: Option<&str>) {
    match text {
        Some(text) => handler.replace_and_mark_text_in_range(None, text, None),
        None => {
            // Cancellation removes the marked text, not just the mark: an
            // unmarked composed string would otherwise stay in the field.
            if let Some(range) = handler.marked_text_range() {
                handler.replace_text_in_range(Some(range), "");
            }
            handler.unmark_text();
        }
    }
}

pub(crate) struct KmsWindow {
    presentation: Rc<RenderTarget>,
    pacer: Rc<FramePacer>,
    events: Rc<WindowEvents>,
    guard: WindowGuard,
    appearance: WindowAppearance,
    title: String,
}

impl KmsWindow {
    pub(crate) fn new(
        presentation: Rc<RenderTarget>,
        pacer: Rc<FramePacer>,
        events: Rc<WindowEvents>,
        guard: WindowGuard,
        handle: AnyWindowHandle,
        appearance: WindowAppearance,
    ) -> Self {
        events.handle.set(Some(handle));
        events.active.set(!events.suspended.get());
        Self {
            presentation,
            pacer,
            events,
            guard,
            appearance,
            title: String::new(),
        }
    }
}

impl Drop for KmsWindow {
    fn drop(&mut self) {
        // The window slot is free before any close callback can reopen one.
        // The presentation itself stays owned by the platform until input has
        // been released during shutdown.
        self.guard.release();
        self.pacer.interrupt_idle("window_closed");
        self.events.handle.set(None);
        self.events.active.set(false);
        let close = self.events.close.take();
        if let Some(close) = close {
            close();
        }
    }
}

impl HasDisplayHandle for KmsWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        let fd = self.presentation.output().card.as_fd().as_raw_fd();
        // SAFETY: the seat device belongs to this window for the whole borrow.
        Ok(unsafe { DisplayHandle::borrow_raw(DrmDisplayHandle::new(fd).into()) })
    }
}

impl HasWindowHandle for KmsWindow {
    fn window_handle(&self) -> Result<RawWindow<'_>, HandleError> {
        let plane = self
            .presentation
            .output()
            .primary_plane()
            .ok_or(HandleError::Unavailable)?;
        // SAFETY: this plane belongs to the DRM device owned by the window.
        Ok(unsafe { RawWindow::borrow_raw(DrmWindowHandle::new(plane.into()).into()) })
    }
}

impl PlatformWindow for KmsWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        self.presentation.display.bounds()
    }
    fn window_bounds(&self) -> WindowBounds {
        WindowBounds::Fullscreen(self.bounds())
    }
    fn content_size(&self) -> Size<Pixels> {
        self.bounds().size
    }
    fn is_maximized(&self) -> bool {
        true
    }
    fn is_fullscreen(&self) -> bool {
        true
    }
    fn resize(&mut self, size: Size<Pixels>) {
        log::debug!("ignoring resize {size:?} for fixed KMS mode");
    }
    fn scale_factor(&self) -> f32 {
        self.presentation.display.scale
    }
    fn appearance(&self) -> WindowAppearance {
        self.appearance
    }
    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        Some(self.presentation.display.clone())
    }
    fn mouse_position(&self) -> Point<Pixels> {
        self.events.position.get()
    }
    fn modifiers(&self) -> Modifiers {
        self.events.modifiers.get()
    }
    fn capslock(&self) -> Capslock {
        self.events.capslock.get()
    }
    fn set_input_handler(&mut self, handler: PlatformInputHandler) {
        self.events.ime.replace(Some(handler));
    }
    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.events.ime.take()
    }
    fn prompt(
        &self,
        _: PromptLevel,
        _: &str,
        _: Option<&str>,
        _: &[PromptButton],
    ) -> Option<oneshot::Receiver<usize>> {
        None
    }
    fn is_active(&self) -> bool {
        self.events.active.get()
    }
    fn visibility(&self) -> WindowVisibility {
        if self.is_active() {
            WindowVisibility::Visible
        } else {
            WindowVisibility::Hidden
        }
    }
    fn is_hovered(&self) -> bool {
        self.events.hovered.get()
    }
    fn background_appearance(&self) -> WindowBackgroundAppearance {
        WindowBackgroundAppearance::Opaque
    }
    fn set_title(&mut self, title: &str) {
        title.clone_into(&mut self.title);
    }
    fn get_title(&self) -> String {
        self.title.clone()
    }

    // Single opaque fullscreen surface, no decorations, window manager or IME.
    fn activate(&self) {}
    fn set_background_appearance(&self, _: WindowBackgroundAppearance) {}
    fn minimize(&self) {}
    fn zoom(&self) {}
    fn toggle_fullscreen(&self) {}
    fn update_ime_position(&self, _: Bounds<Pixels>) {}

    fn frame_waker(&self) -> Option<Rc<dyn Fn()>> {
        let pacer = Rc::downgrade(&self.pacer);
        Some(Rc::new(move || {
            if let Some(pacer) = pacer.upgrade() {
                pacer.request(false);
            }
        }))
    }
    fn schedule_frame(&self) {
        self.pacer.request(false);
    }
    fn on_request_frame(&self, f: Box<dyn FnMut(RequestFrameOptions)>) {
        self.events.frame.replace(Some(f));
        self.pacer.request(true);
    }
    fn on_input(&self, f: InputHandler) {
        self.events.input.replace(Some(f));
    }
    fn on_active_status_change(&self, f: Box<dyn FnMut(bool)>) {
        self.events.active_changed.replace(Some(f));
    }
    fn on_visibility_change(&self, f: Box<dyn FnMut(WindowVisibility)>) {
        self.events.visibility_changed.replace(Some(f));
    }
    fn on_hover_status_change(&self, f: Box<dyn FnMut(bool)>) {
        self.events.hover_changed.replace(Some(f));
    }
    fn on_resize(&self, f: ResizeHandler) {
        self.events.resize.replace(Some(f));
    }
    fn on_moved(&self, f: Box<dyn FnMut()>) {
        self.events.moved.replace(Some(f));
    }
    fn on_display_changed(&self, f: Box<dyn FnMut()>) {
        self.events.display_changed.replace(Some(f));
    }
    fn on_should_close(&self, f: Box<dyn FnMut() -> bool>) {
        self.events.should_close.replace(Some(f));
    }
    fn on_hit_test_window_control(&self, f: HitTest) {
        self.events.hit_test.replace(Some(f));
    }
    fn on_close(&self, f: Box<dyn FnOnce()>) {
        self.events.close.replace(Some(f));
    }
    fn on_appearance_changed(&self, f: Box<dyn FnMut()>) {
        self.events.appearance_changed.replace(Some(f));
    }

    fn draw(&self, scene: &Scene) {
        // Device operations can synchronously queue a seat disable just
        // before calloop gets a chance to deliver the window callbacks.
        if !self.is_active()
            || self.pacer.control.stopping.get()
            || !self.presentation.output().session.is_active()
        {
            return;
        }
        if let Some(trace) = &self.events.first_touch {
            trace.draw_start();
        }
        let start = Instant::now();
        let result = self.presentation.draw(scene);
        if let Some(trace) = &self.events.first_touch {
            trace.present_return(&result);
        }
        match result {
            Ok(result) => self.pacer.drawn(start, result.presented, result.redraw),
            Err(error) => self.pacer.control.fail(error),
        }
    }
    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.presentation.renderer().sprite_atlas().clone()
    }
    fn is_subpixel_rendering_supported(&self) -> bool {
        self.presentation.display.bgr.is_some()
            && self.presentation.renderer().supports_dual_source_blending()
    }
    fn gpu_specs(&self) -> Option<GpuSpecs> {
        self.presentation.renderer().gpu_specs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        KeyDownEvent, Keystroke, MouseDownEvent, MouseMoveEvent, MouseUpEvent, TouchEvent, point,
        px,
    };

    fn key(key: &str, key_char: Option<&str>, modifiers: Modifiers) -> PlatformInput {
        PlatformInput::KeyDown(KeyDownEvent {
            keystroke: Keystroke {
                modifiers,
                key: key.into(),
                key_char: key_char.map(Into::into),
            },
            is_held: false,
            prefer_character_input: false,
        })
    }

    fn touch(id: u64, phase: TouchPhase) -> PlatformInput {
        PlatformInput::Touch(TouchEvent {
            id: TouchId(id),
            phase,
            ..Default::default()
        })
    }

    fn mouse_down(button: MouseButton) -> PlatformInput {
        PlatformInput::MouseDown(MouseDownEvent {
            button,
            ..Default::default()
        })
    }

    fn mouse_up(button: MouseButton) -> PlatformInput {
        PlatformInput::MouseUp(MouseUpEvent {
            button,
            ..Default::default()
        })
    }

    fn mouse_move(button: Option<MouseButton>) -> PlatformInput {
        PlatformInput::MouseMove(MouseMoveEvent {
            position: point(px(1.), px(2.)),
            pressed_button: button,
            ..Default::default()
        })
    }

    fn label(input: &PlatformInput) -> &'static str {
        match input {
            PlatformInput::Touch(event) => match event.phase {
                TouchPhase::Started => "touch_started",
                TouchPhase::Moved => "touch_moved",
                TouchPhase::Ended => "touch_ended",
                TouchPhase::Cancelled => "touch_cancelled",
            },
            PlatformInput::MouseDown(_) => "down",
            PlatformInput::MouseUp(_) => "up",
            PlatformInput::MouseMove(_) => "move",
            _ => "other",
        }
    }

    fn record(events: &WindowEvents) -> Rc<RefCell<Vec<&'static str>>> {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        events.input.replace(Some(Box::new(move |input| {
            log.borrow_mut().push(label(&input));
            DispatchEventResult {
                propagate: true,
                default_prevented: false,
            }
        })));
        seen
    }

    #[test]
    fn contacts_that_started_before_on_input_are_not_replayed() {
        let events = WindowEvents::default();
        // GPUI has not installed on_input yet: the start has no owner.
        assert!(
            !events
                .deliver_input(touch(1, TouchPhase::Started))
                .propagate
        );
        let seen = record(&events);
        events.deliver_input(touch(1, TouchPhase::Moved));
        events.deliver_input(touch(1, TouchPhase::Ended));
        assert!(seen.borrow().is_empty());

        // A contact that starts now is tracked through its whole life.
        events.deliver_input(touch(2, TouchPhase::Started));
        events.deliver_input(touch(2, TouchPhase::Moved));
        events.deliver_input(touch(2, TouchPhase::Ended));
        events.deliver_input(touch(2, TouchPhase::Moved));
        assert_eq!(
            *seen.borrow(),
            ["touch_started", "touch_moved", "touch_ended"]
        );
    }

    #[test]
    fn orphan_pointer_drag_and_release_are_dropped() {
        let events = WindowEvents::default();
        events.deliver_input(mouse_down(MouseButton::Left));
        let seen = record(&events);
        events.deliver_input(mouse_move(Some(MouseButton::Left)));
        events.deliver_input(mouse_up(MouseButton::Left));
        assert!(seen.borrow().is_empty());

        // Hover without a held button is not a contact.
        events.deliver_input(mouse_move(None));
        // A real press owns exactly one drag and release.
        events.deliver_input(mouse_down(MouseButton::Left));
        events.deliver_input(mouse_move(Some(MouseButton::Left)));
        events.deliver_input(mouse_up(MouseButton::Left));
        events.deliver_input(mouse_up(MouseButton::Left));
        assert_eq!(*seen.borrow(), ["move", "down", "move", "up"]);
    }

    #[test]
    fn dispatch_result_is_returned_and_the_callback_is_restored() {
        let events = WindowEvents::default();
        events.input.replace(Some(Box::new(|_| DispatchEventResult {
            propagate: false,
            default_prevented: true,
        })));
        let result = events.deliver_input(mouse_move(None));
        assert!(!result.propagate && result.default_prevented);
        assert!(events.input.borrow().is_some());

        // With no callback the event is unconsumed.
        events.input.take();
        assert!(events.deliver_input(mouse_move(None)).propagate);
    }

    #[derive(Default)]
    struct FakeText {
        marked: Option<Range<usize>>,
        calls: Vec<(&'static str, Option<Range<usize>>, String)>,
        unmarked: usize,
    }

    impl TextInput for FakeText {
        fn marked_text_range(&mut self) -> Option<Range<usize>> {
            self.marked.clone()
        }
        fn replace_text_in_range(&mut self, range: Option<Range<usize>>, text: &str) {
            self.calls.push(("replace", range.clone(), text.to_owned()));
            if range.is_some() {
                self.marked = None;
            }
        }
        fn replace_and_mark_text_in_range(
            &mut self,
            range: Option<Range<usize>>,
            text: &str,
            _selected: Option<Range<usize>>,
        ) {
            self.calls.push(("mark", range, text.to_owned()));
            self.marked = Some(0..text.len());
        }
        fn unmark_text(&mut self) {
            self.unmarked += 1;
            self.marked = None;
        }
    }

    #[test]
    fn printable_keys_commit_only_when_unconsumed() {
        let mut text = FakeText::default();
        assert!(commit_unconsumed_text(
            &mut text,
            &key("a", Some("a"), Modifiers::default()),
            true
        ));
        assert_eq!(text.calls.pop(), Some(("replace", None, "a".to_owned())));

        // Ctrl+a is a shortcut, not text.
        assert!(!commit_unconsumed_text(
            &mut text,
            &key(
                "a",
                Some("a"),
                Modifiers {
                    control: true,
                    ..Default::default()
                }
            ),
            true
        ));
        assert!(text.calls.is_empty());

        // GPUI consumed the key, so it must not also reach the text input.
        assert!(!commit_unconsumed_text(
            &mut text,
            &key("a", Some("a"), Modifiers::default()),
            false
        ));
        assert!(text.calls.is_empty());

        // Non-printable keys have no text to commit.
        assert!(!commit_unconsumed_text(
            &mut text,
            &key("left", None, Modifiers::default()),
            true
        ));
        assert!(text.calls.is_empty());
    }

    #[test]
    fn composition_commit_replaces_the_marked_range() {
        let mut text = FakeText {
            marked: Some(3..6),
            ..Default::default()
        };
        assert!(commit_unconsumed_text(
            &mut text,
            &key("é", Some("é"), Modifiers::default()),
            true
        ));
        assert_eq!(text.calls[0], ("replace", Some(3..6), "é".to_owned()));
        assert_eq!(text.unmarked, 1);
        assert!(text.marked.is_none());
    }

    #[test]
    fn cancelled_preedit_is_removed_not_merely_unmarked() {
        let mut text = FakeText::default();
        apply_preedit(&mut text, Some("compose"));
        assert_eq!(text.marked, Some(0..7));

        apply_preedit(&mut text, None);
        assert_eq!(text.calls[1], ("replace", Some(0..7), String::new()));
        assert_eq!(text.unmarked, 1);
        assert!(text.marked.is_none());

        // Nothing marked: only the mark is cleared.
        apply_preedit(&mut text, None);
        assert_eq!(text.calls.len(), 2);
        assert_eq!(text.unmarked, 2);
    }

    #[test]
    fn window_guard_admits_one_window_and_releases() {
        let guard = WindowGuard::default();
        assert!(guard.acquire());
        assert!(!guard.acquire());
        let window = guard.clone();
        window.release();
        assert!(guard.acquire());
    }
}
