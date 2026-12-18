//! libinput (udev backend) input for the KMS platform.
//!
//! Devices are opened and closed only through libseat's `open_restricted` and
//! `close_restricted` hooks, and the libinput fd is a calloop source. The
//! translation layer ([`Translator`]) is independent of libinput and libseat
//! so synthetic event sequences can drive touch lifetimes, cancellation,
//! transforms, pointer and keyboard in unit tests.
//!
//! No key code, keysym, key name or composed text is logged.

// Keep the full translation API available for synthetic input sequences.
#![allow(dead_code)]

mod ffi;
pub(crate) mod first_touch;
mod mapping;
mod pointer;
mod touch;

pub use mapping::{InputMapping, Rotation};
pub use pointer::{PointerState, mouse_button};
pub use touch::{DeviceId, HoldDiagnostic, TouchKind, TouchSample, TouchTracker};

use crate::{
    KeyboardOptions,
    hold::HoldEvent,
    keyboard::{KeyOutput, Keyboard, RepeatSource},
    seat::{SeatDevice, Session},
};
use anyhow::{Context as _, Result, bail, ensure};
use calloop::{
    LoopHandle, PostAction, RegistrationToken,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use first_touch::FirstTouch;
use gpui::{Keystroke, Modifiers, MouseButton, Pixels, PlatformInput, Point, point, px};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    ffi::{CStr, CString, c_char, c_int, c_void},
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
    os::unix::ffi::OsStrExt,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    rc::Rc,
    time::Instant,
};
use udev::AsRaw;

/// Receives translated GPUI input. Implemented by the platform window wiring.
pub trait InputSink {
    fn handle_input(&mut self, input: PlatformInput);
    /// Forward compose pre-edit text to the focused input handler when available.
    fn handle_preedit(&mut self, _text: Option<&str>) {}
}

impl<F: FnMut(PlatformInput)> InputSink for F {
    fn handle_input(&mut self, input: PlatformInput) {
        self(input)
    }
}

/// Asks the session layer to switch to a VT. Wired to
/// `libseat::Seat::switch_session` by the platform; never performed here.
pub type VtSwitchCallback = Rc<dyn Fn(u8) -> Result<()>>;

/// Input settings for one seat.
#[derive(Clone, Debug)]
pub struct InputConfig {
    pub mapping: InputMapping,
    pub keyboard: KeyboardOptions,
    pub vt_switch: bool,
    /// Opt-in stationary touch cancellation diagnostic. The backend cancels a
    /// stationary contact after [`touch::HOLD_DELAY`] through the ordinary
    /// touch-cancel path; the widget only ever sees a platform cancellation.
    pub verify_hold: bool,
}

/// One translated outcome that is not a GPUI input.
#[derive(Clone, Debug)]
pub enum InputAction {
    Platform(PlatformInput),
    /// Opt-in hold evidence. It shares the platform queue so a lift can never
    /// overtake an earlier contact from the same libinput batch.
    Hold(HoldEvent),
    VtSwitch(u8),
    RepeatStart {
        keycode: u32,
        keystroke: Keystroke,
    },
    RepeatStop {
        keycode: u32,
    },
    PreEdit(Option<String>),
}

impl From<KeyOutput> for InputAction {
    fn from(output: KeyOutput) -> Self {
        match output {
            KeyOutput::Input(input) => Self::Platform(input),
            KeyOutput::VtSwitch(n) => Self::VtSwitch(n),
            KeyOutput::RepeatStart { keycode, keystroke } => {
                Self::RepeatStart { keycode, keystroke }
            }
            KeyOutput::RepeatStop { keycode } => Self::RepeatStop { keycode },
            KeyOutput::PreEdit(text) => Self::PreEdit(text),
        }
    }
}

/// The pure translation state machine: mapping, pointer, touch and keyboard.
pub struct Translator {
    mapping: InputMapping,
    pointer: PointerState,
    touch: TouchTracker,
    keyboard: Keyboard,
}

impl Translator {
    pub fn new(mapping: InputMapping, keyboard: &KeyboardOptions, vt_switch: bool) -> Result<Self> {
        Ok(Self {
            mapping,
            pointer: PointerState::default(),
            touch: TouchTracker::default(),
            keyboard: Keyboard::new(keyboard, vt_switch)?,
        })
    }

    pub fn mapping(&self) -> InputMapping {
        self.mapping
    }

    /// Reconnect or mode change: keep contacts but map later coordinates with
    /// the new geometry. Callers cancel contacts first when the device changed.
    pub fn set_mapping(&mut self, mapping: InputMapping) {
        self.mapping = mapping;
        let position = self.pointer.position();
        self.pointer.set_position(position, mapping);
    }

    pub fn modifiers(&self) -> Modifiers {
        self.keyboard.modifiers()
    }

    pub fn key(&mut self, keycode: u32, pressed: bool) -> Vec<InputAction> {
        self.keyboard
            .key(keycode, pressed)
            .into_iter()
            .map(InputAction::from)
            .collect()
    }

    pub fn pointer_motion(&mut self, dx: f32, dy: f32) -> Vec<InputAction> {
        let event = self
            .pointer
            .motion_relative(dx, dy, self.mapping, self.keyboard.modifiers());
        vec![InputAction::Platform(PlatformInput::MouseMove(event))]
    }

    pub fn pointer_motion_absolute(&mut self, x: f32, y: f32) -> Vec<InputAction> {
        let event = self
            .pointer
            .motion_absolute(x, y, self.mapping, self.keyboard.modifiers());
        vec![InputAction::Platform(PlatformInput::MouseMove(event))]
    }

    pub fn pointer_button(&mut self, code: u32, pressed: bool, now: Instant) -> Vec<InputAction> {
        let Some(button) = mouse_button(code) else {
            return Vec::new();
        };
        self.pointer
            .button(button, pressed, now, self.keyboard.modifiers())
            .into_iter()
            .map(InputAction::Platform)
            .collect()
    }

    pub fn pointer_scroll_wheel(
        &mut self,
        horizontal_v120: f32,
        vertical_v120: f32,
    ) -> Vec<InputAction> {
        let event = self.pointer.scroll_wheel(
            horizontal_v120,
            vertical_v120,
            self.mapping,
            self.keyboard.modifiers(),
        );
        vec![InputAction::Platform(PlatformInput::Scroll(event))]
    }

    pub fn pointer_scroll_pixels(&mut self, dx: f32, dy: f32) -> Vec<InputAction> {
        let event = self
            .pointer
            .scroll_pixels(dx, dy, self.mapping, self.keyboard.modifiers());
        vec![InputAction::Platform(PlatformInput::Scroll(event))]
    }

    /// One decoded touch sample. Coordinates are native scan-out pixels.
    pub fn touch(&mut self, sample: TouchSample) -> Vec<InputAction> {
        let sample = TouchSample {
            position: sample
                .position
                .map(|position| self.mapping.map(position.x.as_f32(), position.y.as_f32())),
            ..sample
        };
        self.touch
            .handle(sample)
            .into_iter()
            .map(|event| InputAction::Platform(PlatformInput::Touch(event)))
            .collect()
    }

    pub fn touch_cancel_device(&mut self, device: DeviceId) -> Vec<InputAction> {
        self.touch
            .cancel_device(device)
            .into_iter()
            .map(|event| InputAction::Platform(PlatformInput::Touch(event)))
            .collect()
    }

    /// Cancel exactly one contact through the production tracker path. The
    /// opt-in hold diagnostic uses this so a second contact is never ended by
    /// an unrelated hold timer.
    pub fn touch_cancel_contact(&mut self, device: DeviceId, slot: i32) -> Vec<InputAction> {
        self.touch
            .cancel_contact(device, slot)
            .into_iter()
            .map(|event| InputAction::Platform(PlatformInput::Touch(event)))
            .collect()
    }

    /// Cancel every active contact through the same tracker path used by seat
    /// loss. Used by the opt-in hold diagnostic so GPUI sees a real platform
    /// `TouchPhase::Cancelled`, never a widget-state shortcut.
    pub fn touch_cancel_all(&mut self) -> Vec<InputAction> {
        self.touch
            .cancel_all()
            .into_iter()
            .map(|event| InputAction::Platform(PlatformInput::Touch(event)))
            .collect()
    }

    pub fn keyboard_reset(&mut self) -> Vec<InputAction> {
        self.keyboard
            .reset()
            .into_iter()
            .map(InputAction::from)
            .collect()
    }

    pub fn pointer_release_all(&mut self) -> Vec<InputAction> {
        self.pointer
            .release_all(self.keyboard.modifiers())
            .into_iter()
            .map(InputAction::Platform)
            .collect()
    }

    /// Release only the buttons one device owns. Used when that device is
    /// removed so other pointers keep their pressed state.
    pub fn pointer_release_buttons(
        &mut self,
        buttons: &[MouseButton],
        cancelled: bool,
    ) -> Vec<InputAction> {
        self.pointer
            .release_buttons(buttons, self.keyboard.modifiers(), cancelled)
            .into_iter()
            .map(InputAction::Platform)
            .collect()
    }

    /// Release every held pointer button, cancel every contact and reset the
    /// keyboard. Each held state ends exactly once, even across repeated calls.
    pub fn cancel_all(&mut self) -> Vec<InputAction> {
        let mut output: Vec<_> = self
            .pointer
            .release_all(self.keyboard.modifiers())
            .into_iter()
            .map(InputAction::Platform)
            .collect();
        output.extend(
            self.touch
                .cancel_all()
                .into_iter()
                .map(|event| InputAction::Platform(PlatformInput::Touch(event))),
        );
        self.pointer.reset();
        output.extend(self.keyboard.reset().into_iter().map(InputAction::from));
        output
    }
}

#[derive(Debug)]
struct DeviceInfo {
    sysname: String,
    name: String,
    keyboard: bool,
    pointer: bool,
    touch: bool,
    /// Evdev key codes this device still holds down.
    keys: Vec<u32>,
    /// Pointer buttons this device still holds down.
    buttons: Vec<MouseButton>,
}

impl DeviceInfo {
    fn new(sysname: String, name: String, keyboard: bool, pointer: bool, touch: bool) -> Self {
        Self {
            sysname,
            name,
            keyboard,
            pointer,
            touch,
            keys: Vec::new(),
            buttons: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TouchAxis {
    X,
    Y,
}

/// A libinput event decoded while the backend borrow is held.
///
/// Handling is deliberately separate from decoding: the native event is
/// destroyed and the `InputInner` borrow released before any sink callback.
#[derive(Debug)]
enum NativeEvent {
    DeviceAdded {
        id: u64,
        info: DeviceInfo,
    },
    DeviceRemoved {
        id: u64,
    },
    Key {
        device: u64,
        keycode: u32,
        pressed: bool,
    },
    PointerMotion {
        device: u64,
        dx: f64,
        dy: f64,
    },
    PointerMotionAbsolute {
        device: u64,
        x: f64,
        y: f64,
    },
    PointerButton {
        device: u64,
        button: u32,
        pressed: bool,
        time: Instant,
    },
    ScrollWheel {
        device: u64,
        horizontal: f32,
        vertical: f32,
    },
    ScrollPixels {
        device: u64,
        horizontal: f32,
        vertical: f32,
    },
    Touch {
        device: u64,
        slot: i32,
        kind: TouchKind,
        position: Option<Point<Pixels>>,
    },
}

/// Seat-wide translation and device bookkeeping.
///
/// `handle` only mutates state and returns actions. It never calls the sink,
/// so a sink may synchronously suspend, close or otherwise re-borrow the
/// backend while it handles one action.
struct Router {
    translator: Translator,
    devices: HashMap<u64, DeviceInfo>,
    suspended: bool,
    hold: HoldDiagnostic,
    first_touch: Option<Rc<FirstTouch>>,
}

impl Router {
    fn new(translator: Translator) -> Self {
        Self::with_hold(translator, false)
    }

    fn with_hold(translator: Translator, verify_hold: bool) -> Self {
        Self {
            translator,
            devices: HashMap::new(),
            suspended: false,
            hold: HoldDiagnostic::new(verify_hold),
            first_touch: None,
        }
    }

    fn is_suspended(&self) -> bool {
        self.suspended
    }

    fn known(&self, device: u64) -> bool {
        self.devices.contains_key(&device)
    }

    fn handle(&mut self, event: NativeEvent) -> Vec<InputAction> {
        self.handle_at(event, Instant::now())
    }

    /// Explicit clock for the deterministic hold tests.
    fn handle_at(&mut self, event: NativeEvent, now: Instant) -> Vec<InputAction> {
        match event {
            NativeEvent::DeviceAdded { id, info } => {
                log::info!(
                    "input device added: {} ({}) keyboard={} pointer={} touch={}",
                    info.name,
                    info.sysname,
                    info.keyboard,
                    info.pointer,
                    info.touch
                );
                self.devices.insert(id, info);
                Vec::new()
            }
            NativeEvent::DeviceRemoved { id } => self.device_removed(id),
            NativeEvent::Key {
                device,
                keycode,
                pressed,
            } => self.key(device, keycode, pressed),
            NativeEvent::PointerMotion { device, dx, dy } => {
                if !self.known(device) {
                    return Vec::new();
                }
                self.translator.pointer_motion(dx as f32, dy as f32)
            }
            NativeEvent::PointerMotionAbsolute { device, x, y } => {
                if !self.known(device) {
                    return Vec::new();
                }
                self.translator.pointer_motion_absolute(x as f32, y as f32)
            }
            NativeEvent::PointerButton {
                device,
                button,
                pressed,
                time,
            } => self.pointer_button(device, button, pressed, time),
            NativeEvent::ScrollWheel {
                device,
                horizontal,
                vertical,
            } => {
                if !self.known(device) {
                    return Vec::new();
                }
                self.translator.pointer_scroll_wheel(horizontal, vertical)
            }
            NativeEvent::ScrollPixels {
                device,
                horizontal,
                vertical,
            } => {
                if !self.known(device) {
                    return Vec::new();
                }
                self.translator.pointer_scroll_pixels(horizontal, vertical)
            }
            NativeEvent::Touch {
                device,
                slot,
                kind,
                position,
            } => {
                let trace = self
                    .first_touch
                    .as_deref()
                    .filter(|_| kind == TouchKind::Down);
                if !self.known(device) {
                    if let Some(trace) = trace {
                        trace.bind(None);
                    }
                    return Vec::new();
                }
                let sample = TouchSample {
                    device: DeviceId(device),
                    slot,
                    kind,
                    position,
                };
                // Translate first so the diagnostic can identify the GPUI
                // contact a later claim will name, then put its evidence
                // before this sample's platform actions in the same queue.
                let platform = self.translator.touch(sample);
                let started = platform.iter().find_map(|action| match action {
                    InputAction::Platform(PlatformInput::Touch(event))
                        if event.phase == gpui::TouchPhase::Started =>
                    {
                        Some(event.id)
                    }
                    _ => None,
                });
                if let Some(trace) = trace {
                    trace.bind(started);
                }
                let mut actions: Vec<InputAction> = self
                    .hold
                    .observe_contact(sample, now, started)
                    .into_iter()
                    .map(InputAction::Hold)
                    .collect();
                actions.extend(platform);
                actions
            }
        }
    }

    fn key(&mut self, device: u64, keycode: u32, pressed: bool) -> Vec<InputAction> {
        {
            let Some(info) = self.devices.get_mut(&device) else {
                return Vec::new();
            };
            if pressed {
                if !info.keys.contains(&keycode) {
                    info.keys.push(keycode);
                }
            } else {
                info.keys.retain(|key| *key != keycode);
            }
        }
        self.translator.key(keycode, pressed)
    }

    fn pointer_button(
        &mut self,
        device: u64,
        button: u32,
        pressed: bool,
        time: Instant,
    ) -> Vec<InputAction> {
        let Some(info) = self.devices.get(&device) else {
            return Vec::new();
        };
        let mapped = mouse_button(button);
        let owned = mapped.is_some_and(|button| info.buttons.contains(&button));
        // Another device owns this press. Its release must not clear that
        // device's state or synthesize a click here.
        if !pressed && mapped.is_some() && !owned {
            return Vec::new();
        }
        let actions = self.translator.pointer_button(button, pressed, time);
        if let Some(button) = mapped
            && let Some(info) = self.devices.get_mut(&device)
        {
            if pressed {
                // Only record a press GPUI accepted; a duplicate from a
                // second device is not owned by it.
                let accepted = actions.iter().any(|action| {
                    matches!(action, InputAction::Platform(PlatformInput::MouseDown(_)))
                });
                if accepted && !info.buttons.contains(&button) {
                    info.buttons.push(button);
                }
            } else if owned {
                info.buttons.retain(|held| *held != button);
            }
        }
        actions
    }

    fn device_removed(&mut self, id: u64) -> Vec<InputAction> {
        let Some(info) = self.devices.remove(&id) else {
            return Vec::new();
        };
        let mut actions: Vec<InputAction> = self
            .hold
            .forget_device(DeviceId(id))
            .into_iter()
            .map(InputAction::Hold)
            .collect();
        actions.extend(self.translator.touch_cancel_device(DeviceId(id)));
        // End only this device's held keys. The XKB state is shared, so a
        // normal release updates the modifiers without clearing other
        // keyboards' keys.
        for keycode in info.keys.iter().rev().copied() {
            actions.push(InputAction::RepeatStop { keycode });
            actions.extend(self.translator.key(keycode, false));
        }
        if !info.buttons.is_empty() {
            actions.extend(self.translator.pointer_release_buttons(&info.buttons, true));
        }
        log::info!(
            "input device removed: {} ({}) keyboard={} pointer={} touch={}",
            info.name,
            info.sysname,
            info.keyboard,
            info.pointer,
            info.touch
        );
        actions
    }

    fn suspend(&mut self) -> Vec<InputAction> {
        if self.suspended {
            return Vec::new();
        }
        self.suspended = true;
        if let Some(trace) = &self.first_touch {
            trace.suspend();
        }
        // End each held key through the normal XKB release path so GPUI sees
        // a matching key up. Duplicate codes across keyboards are released
        // once in the shared seat state.
        let mut keys = Vec::new();
        for info in self.devices.values() {
            for keycode in info.keys.iter().rev().copied() {
                if !keys.contains(&keycode) {
                    keys.push(keycode);
                }
            }
        }
        let mut actions = Vec::new();
        for keycode in keys {
            actions.push(InputAction::RepeatStop { keycode });
            actions.extend(self.translator.key(keycode, false));
        }
        self.devices.clear();
        actions.extend(self.hold.disarm().into_iter().map(InputAction::Hold));
        actions.extend(self.translator.cancel_all());
        actions
    }

    /// Deadline of the opt-in held-contact diagnostic, if one is armed.
    fn hold_deadline(&self) -> Option<Instant> {
        self.hold.deadline()
    }

    /// Cancel the armed hold once its deadline has passed. Returns the
    /// production touch-cancellation actions, or nothing when it is not due.
    /// The round is permanently disarmed by the injection; only the matching
    /// physical up can complete it. The evidence event is queued before the
    /// cancellation it describes.
    fn cancel_held_if_due(&mut self, now: Instant) -> Vec<InputAction> {
        let Some(contact) = self.hold.take_due(now) else {
            return Vec::new();
        };
        let actions = self
            .translator
            .touch_cancel_contact(contact.device, contact.slot);
        let injected = matches!(
            actions.as_slice(),
            [InputAction::Platform(PlatformInput::Touch(event))]
                if event.phase == gpui::TouchPhase::Cancelled
        );
        let mut output = Vec::new();
        if let Some(event) = self.hold.confirm_injection(contact.hold, injected) {
            output.push(InputAction::Hold(event));
        }
        if injected {
            output.extend(actions);
        }
        output
    }

    /// Arm the parked contact after the widget claimed it. The claim carries
    /// only the GPUI touch id; device and slot stay inside the backend.
    fn claim_hold(&mut self, touch: gpui::TouchId) -> Vec<InputAction> {
        self.hold
            .claim(touch)
            .into_iter()
            .map(InputAction::Hold)
            .collect()
    }

    fn resume(&mut self) {
        self.suspended = false;
        self.devices.clear();
    }

    fn shutdown(&mut self) -> Vec<InputAction> {
        self.suspend()
    }
}

/// Translate one decoded libinput batch in order.
///
/// libinput emits a removed device's releases before `DEVICE_REMOVED`. Handing
/// those releases to GPUI would let a disappearing pointer activate the
/// control under it, so a release from a device removed later in the same
/// batch is dropped; the removal then emits its cancelled release. Other
/// devices in the batch are unaffected.
fn process_batch(router: &mut Router, events: Vec<NativeEvent>) -> Vec<InputAction> {
    let mut removal_at = HashMap::new();
    for (index, event) in events.iter().enumerate() {
        if let NativeEvent::DeviceRemoved { id } = event {
            removal_at.entry(*id).or_insert(index);
        }
    }
    let mut actions = Vec::new();
    for (index, event) in events.into_iter().enumerate() {
        if let NativeEvent::PointerButton {
            device,
            pressed: false,
            ..
        } = &event
            && removal_at
                .get(device)
                .is_some_and(|removal| *removal > index)
        {
            continue;
        }
        actions.extend(router.handle(event));
    }
    actions
}

/// libinput keeps this pointer for the lifetime of the context, so the
/// callback table has to have static storage.
static LIBINPUT_INTERFACE: ffi::libinput_interface = ffi::libinput_interface {
    open_restricted: Some(open_restricted),
    close_restricted: Some(close_restricted),
};

/// Tracks whether the libinput calloop source should be registered and maps
/// suspend/resume requests made from inside its callback to a `PostAction`.
/// calloop cannot enable or disable a source from within its own callback.
#[derive(Default)]
struct SourceGate {
    in_callback: Cell<bool>,
    pending: Cell<Option<bool>>,
}

impl SourceGate {
    /// Mark the start of the source callback.
    fn enter(&self) {
        self.in_callback.set(true);
    }

    /// Mark the end of the callback and return the deferred source state.
    fn leave(&self) -> Option<bool> {
        self.in_callback.set(false);
        self.pending.take()
    }

    /// Whether the caller may change the source registration right now.
    /// Inside a callback the request is deferred instead.
    fn request(&self, enabled: bool) -> bool {
        if self.in_callback.get() {
            self.pending.set(Some(enabled));
            false
        } else {
            true
        }
    }
}

/// Owns the libinput context and the calloop registration.
pub struct Input {
    inner: Option<Rc<RefCell<InputInner>>>,
    token: Option<RegistrationToken>,
    handle: LoopHandle<'static, ()>,
    source: Rc<SourceGate>,
}

impl Input {
    /// Create the udev context on the seat and register its fd with calloop.
    ///
    /// The session must already be active. `vt` performs VT switches; pass
    /// `None` to only detect and consume Ctrl+Alt+Fn.
    pub fn open(
        session: &Session,
        handle: &LoopHandle<'static, ()>,
        config: InputConfig,
        sink: Rc<RefCell<dyn InputSink>>,
        vt: Option<VtSwitchCallback>,
        first_touch: Option<Rc<FirstTouch>>,
    ) -> Result<Self> {
        session.check_active()?;
        let translator = Translator::new(config.mapping, &config.keyboard, config.vt_switch)?;
        let udev = udev::Udev::new().context("create udev context")?;
        // The RefCell lives inside the Rc allocation, so this pointer stays
        // valid while any clone of the Rc is alive. InputInner keeps one
        // alive until after libinput_unref in its Drop.
        let opener = Rc::new(RefCell::new(SeatOpener {
            session: session.clone(),
            devices: HashMap::new(),
        }));
        let user_data = Rc::as_ptr(&opener).cast::<c_void>().cast_mut();
        // SAFETY: the interface has static storage and the opener outlives
        // the context, which udev stays valid for this call.
        let context = unsafe {
            ffi::libinput_udev_create_context(&LIBINPUT_INTERFACE, user_data, udev.as_raw().cast())
        };
        ensure!(
            !context.is_null(),
            "libinput could not create a udev context"
        );

        let seat_name = CString::new(session.name()).context("seat name")?;
        // SAFETY: context is valid and the seat name is NUL-terminated.
        let assigned = unsafe { ffi::libinput_udev_assign_seat(context, seat_name.as_ptr()) };
        if assigned != 0 {
            // SAFETY: the context is ours and no source was registered yet.
            // The local opener is still alive for close_restricted.
            unsafe { ffi::libinput_unref(context) };
            bail!("libinput could not assign seat {}", session.name());
        }

        let inner = Rc::new_cyclic(|weak| {
            let repeat_emit: Rc<RefCell<dyn FnMut(PlatformInput)>> = {
                let weak = weak.clone();
                Rc::new(RefCell::new(move |input| {
                    if let Some(inner) = weak.upgrade() {
                        deliver_repeat(&inner, input);
                    }
                }))
            };
            let repeat = RepeatSource::new(
                handle.clone(),
                config.keyboard.repeat_delay,
                config.keyboard.repeat_hz,
                repeat_emit,
            );
            RefCell::new(InputInner {
                context,
                _udev: udev,
                opener,
                router: Router {
                    first_touch,
                    ..Router::with_hold(translator, config.verify_hold)
                },
                repeat,
                hold: HoldTimer::new(handle.clone()),
                delivery: Delivery::default(),
                sink,
                vt,
            })
        });

        // assign_seat queues the devices that already exist. Drain them now
        // so the first dispatch after registration only sees new events.
        {
            let actions = inner
                .borrow_mut()
                .dispatch()
                .context("drain initial libinput devices")?;
            deliver_actions(&inner, actions);
            inner.borrow_mut().sync_hold(&inner);
        }

        // SAFETY: libinput owns the fd; a duplicate keeps the calloop source
        // valid independently, and both stay alive together in InputInner.
        let raw_fd = unsafe { ffi::libinput_get_fd(context) };
        ensure!(raw_fd >= 0, "libinput returned no fd");
        // SAFETY: dup returns a new owned descriptor or -1.
        let duplicate = unsafe { libc::dup(raw_fd) };
        ensure!(duplicate >= 0, "cannot duplicate the libinput fd");
        // SAFETY: duplicate is a fresh owned descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(duplicate) };

        let weak = Rc::downgrade(&inner);
        let gate = Rc::new(SourceGate::default());
        let callback_gate = gate.clone();
        let source = Generic::new(fd, calloop::Interest::READ, calloop::Mode::Level);
        let token = handle
            .insert_source(source, move |_readiness, _fd, _| {
                callback_gate.enter();
                let action = handle_source_event(&weak);
                let action = match callback_gate.leave() {
                    // A suspend/resume requested by the sink is applied by the
                    // loop after this callback, never re-entered from inside it.
                    Some(false) => PostAction::Disable,
                    Some(true) => PostAction::Continue,
                    None => action,
                };
                Ok(action)
            })
            .map_err(|error| error.error)?;

        Ok(Self {
            inner: Some(inner),
            token: Some(token),
            handle: handle.clone(),
            source: gate,
        })
    }

    /// Seat disabled or lost: cancel input once, stop repeat, then suspend the
    /// libinput context so libseat can close the devices.
    pub fn suspend(&mut self) {
        let inner = self.inner.clone();
        let actions = match &inner {
            Some(inner) => inner.borrow_mut().suspend(),
            None => Vec::new(),
        };
        // A suspended context can leave the fd readable; stop watching it
        // until resume instead of spinning on queued events. Inside the
        // source callback this is deferred to a PostAction instead.
        if let Some(token) = &self.token
            && self.source.request(false)
            && let Err(error) = self.handle.disable(token)
        {
            log::debug!("cannot disable the libinput source: {error}");
        }
        // Deliver only after the borrow is gone and the source is disabled:
        // a sink may synchronously resume or close the backend.
        if let Some(inner) = &inner {
            deliver_actions(inner, actions);
            if let Ok(mut host) = inner.try_borrow_mut() {
                host.sync_hold(inner);
            }
        }
    }

    /// Seat re-enabled: resume libinput and drain the re-added devices.
    pub fn resume(&mut self) -> Result<()> {
        let inner = self.inner.clone();
        let actions = match &inner {
            Some(inner) => inner.borrow_mut().resume()?,
            None => return Ok(()),
        };
        if let Some(token) = &self.token
            && self.source.request(true)
        {
            self.handle
                .enable(token)
                .map_err(|error| anyhow::anyhow!("cannot enable the libinput source: {error}"))?;
        }
        if let Some(inner) = &inner {
            deliver_actions(inner, actions);
            if let Ok(mut host) = inner.try_borrow_mut() {
                host.sync_hold(inner);
            }
        }
        Ok(())
    }

    /// Apply a new display geometry after a mode change or reconnect.
    pub fn set_mapping(&mut self, mapping: InputMapping) {
        if let Some(inner) = &self.inner {
            inner.borrow_mut().router.translator.set_mapping(mapping);
        }
    }

    pub fn is_suspended(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.borrow().router.is_suspended())
    }

    /// Remove the calloop source and drop the libinput context.
    pub fn close(&mut self) {
        if let Some(token) = self.token.take() {
            self.handle.remove(token);
        }
        if let Some(inner) = self.inner.take() {
            let actions = inner.borrow_mut().shutdown();
            deliver_actions(&inner, actions);
            if let Ok(mut host) = inner.try_borrow_mut() {
                host.sync_hold(&inner);
            }
            drop(inner);
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.close();
    }
}

struct InputInner {
    context: *mut ffi::libinput,
    /// libinput references the udev context, but keep ours alive too.
    _udev: udev::Udev,
    opener: Rc<RefCell<SeatOpener>>,
    router: Router,
    repeat: RepeatSource,
    hold: HoldTimer,
    delivery: Delivery,
    sink: Rc<RefCell<dyn InputSink>>,
    vt: Option<VtSwitchCallback>,
}

impl Drop for InputInner {
    fn drop(&mut self) {
        if !self.context.is_null() {
            // SAFETY: this context was created in open() and is owned here.
            // libinput closes every device through close_restricted before it
            // returns, while `opener` and `_udev` are still alive: fields are
            // dropped only after this Drop body.
            unsafe { ffi::libinput_unref(self.context) };
            self.context = std::ptr::null_mut();
        }
    }
}

impl InputInner {
    /// Dispatch and decode libinput events. The returned actions must be
    /// delivered after this borrow is released.
    fn dispatch(&mut self) -> Result<Vec<InputAction>> {
        if self.router.is_suspended() {
            // Never translate events queued around a suspend.
            self.discard_events();
            return Ok(Vec::new());
        }
        // SAFETY: the context is valid and only used on this thread.
        if unsafe { ffi::libinput_dispatch(self.context) } != 0 {
            bail!("libinput_dispatch failed");
        }
        let mut events = Vec::new();
        loop {
            // SAFETY: dispatch completed; each event is destroyed below.
            let event = unsafe { ffi::libinput_get_event(self.context) };
            if event.is_null() {
                break;
            }
            if let Some(native) = self.decode_event(event) {
                if let Some(trace) = &self.router.first_touch {
                    trace.decoded(&native);
                }
                events.push(native);
            }
            // Destroy the native event before touching any translated state
            // or calling out.
            // SAFETY: the event came from this context and is consumed once.
            unsafe { ffi::libinput_event_destroy(event) };
        }
        Ok(process_batch(&mut self.router, events))
    }

    fn decode_event(&self, event: *mut ffi::libinput_event) -> Option<NativeEvent> {
        // SAFETY: event is a valid base event owned by this context.
        let kind = unsafe { ffi::libinput_event_get_type(event) };
        // SAFETY: the device, when present, is valid for this event.
        let device = unsafe { ffi::libinput_event_get_device(event) };
        let id = if device.is_null() {
            0
        } else {
            // SAFETY: device is valid for this event.
            unsafe { ffi::device_id(device) }
        };
        match kind {
            ffi::LIBINPUT_EVENT_DEVICE_ADDED => {
                if device.is_null() {
                    return None;
                }
                // SAFETY: device belongs to the event; only copied values
                // escape this scope.
                let (sysname, name) = unsafe {
                    (
                        ffi::device_name(device, true),
                        ffi::device_name(device, false),
                    )
                };
                // SAFETY: device is valid for this scope.
                let keyboard = unsafe {
                    ffi::libinput_device_has_capability(device, ffi::LIBINPUT_DEVICE_CAP_KEYBOARD)
                } != 0;
                let pointer = unsafe {
                    ffi::libinput_device_has_capability(device, ffi::LIBINPUT_DEVICE_CAP_POINTER)
                } != 0;
                let touch = unsafe {
                    ffi::libinput_device_has_capability(device, ffi::LIBINPUT_DEVICE_CAP_TOUCH)
                } != 0;
                Some(NativeEvent::DeviceAdded {
                    id,
                    info: DeviceInfo::new(sysname, name, keyboard, pointer, touch),
                })
            }
            ffi::LIBINPUT_EVENT_DEVICE_REMOVED => Some(NativeEvent::DeviceRemoved { id }),
            ffi::LIBINPUT_EVENT_KEYBOARD_KEY => {
                // SAFETY: the event type was checked above.
                let keyboard = unsafe { ffi::libinput_event_get_keyboard_event(event) };
                if keyboard.is_null() {
                    return None;
                }
                // SAFETY: keyboard is the matching typed event.
                let keycode = unsafe { ffi::libinput_event_keyboard_get_key(keyboard) };
                // SAFETY: keyboard is the matching typed event.
                let pressed = unsafe {
                    ffi::libinput_event_keyboard_get_key_state(keyboard)
                        == ffi::LIBINPUT_KEY_STATE_PRESSED
                };
                Some(NativeEvent::Key {
                    device: id,
                    keycode,
                    pressed,
                })
            }
            ffi::LIBINPUT_EVENT_POINTER_MOTION => {
                // SAFETY: the event type was checked above.
                let pointer = unsafe { ffi::libinput_event_get_pointer_event(event) };
                if pointer.is_null() {
                    return None;
                }
                // SAFETY: pointer is the matching typed event.
                let (dx, dy) = unsafe {
                    (
                        ffi::libinput_event_pointer_get_dx(pointer),
                        ffi::libinput_event_pointer_get_dy(pointer),
                    )
                };
                Some(NativeEvent::PointerMotion { device: id, dx, dy })
            }
            ffi::LIBINPUT_EVENT_POINTER_MOTION_ABSOLUTE => {
                // SAFETY: the event type was checked above.
                let pointer = unsafe { ffi::libinput_event_get_pointer_event(event) };
                if pointer.is_null() {
                    return None;
                }
                let mapping = self.router.translator.mapping();
                let (width, height) = (
                    mapping.width().round().max(1.) as u32,
                    mapping.height().round().max(1.) as u32,
                );
                // SAFETY: pointer is the matching typed event.
                let (x, y) = unsafe {
                    (
                        ffi::libinput_event_pointer_get_absolute_x_transformed(pointer, width),
                        ffi::libinput_event_pointer_get_absolute_y_transformed(pointer, height),
                    )
                };
                Some(NativeEvent::PointerMotionAbsolute { device: id, x, y })
            }
            ffi::LIBINPUT_EVENT_POINTER_BUTTON => {
                // SAFETY: the event type was checked above.
                let pointer = unsafe { ffi::libinput_event_get_pointer_event(event) };
                if pointer.is_null() {
                    return None;
                }
                // SAFETY: pointer is the matching typed event.
                let button = unsafe { ffi::libinput_event_pointer_get_button(pointer) };
                // SAFETY: pointer is the matching typed event.
                let pressed = unsafe {
                    ffi::libinput_event_pointer_get_button_state(pointer)
                        == ffi::LIBINPUT_BUTTON_STATE_PRESSED
                };
                Some(NativeEvent::PointerButton {
                    device: id,
                    button,
                    pressed,
                    time: Instant::now(),
                })
            }
            ffi::LIBINPUT_EVENT_POINTER_SCROLL_WHEEL => {
                // SAFETY: the event type was checked above.
                let pointer = unsafe { ffi::libinput_event_get_pointer_event(event) };
                if pointer.is_null() {
                    return None;
                }
                let (horizontal, vertical) = scroll_axes(
                    axis_v120(pointer, ffi::LIBINPUT_POINTER_AXIS_SCROLL_HORIZONTAL),
                    axis_v120(pointer, ffi::LIBINPUT_POINTER_AXIS_SCROLL_VERTICAL),
                );
                Some(NativeEvent::ScrollWheel {
                    device: id,
                    horizontal,
                    vertical,
                })
            }
            ffi::LIBINPUT_EVENT_POINTER_SCROLL_FINGER
            | ffi::LIBINPUT_EVENT_POINTER_SCROLL_CONTINUOUS => {
                // SAFETY: the event type was checked above.
                let pointer = unsafe { ffi::libinput_event_get_pointer_event(event) };
                if pointer.is_null() {
                    return None;
                }
                let (horizontal, vertical) = scroll_axes(
                    axis_value(pointer, ffi::LIBINPUT_POINTER_AXIS_SCROLL_HORIZONTAL) as f32,
                    axis_value(pointer, ffi::LIBINPUT_POINTER_AXIS_SCROLL_VERTICAL) as f32,
                );
                Some(NativeEvent::ScrollPixels {
                    device: id,
                    horizontal,
                    vertical,
                })
            }
            ffi::LIBINPUT_EVENT_TOUCH_DOWN
            | ffi::LIBINPUT_EVENT_TOUCH_MOTION
            | ffi::LIBINPUT_EVENT_TOUCH_UP
            | ffi::LIBINPUT_EVENT_TOUCH_CANCEL => self.decode_touch(event, kind),
            // Frames only group events; GPUI consumes each sample directly.
            ffi::LIBINPUT_EVENT_TOUCH_FRAME => None,
            _ => None,
        }
    }

    fn decode_touch(
        &self,
        event: *mut ffi::libinput_event,
        kind: ffi::libinput_event_type,
    ) -> Option<NativeEvent> {
        // SAFETY: the caller checked that this is a touch event.
        let touch = unsafe { ffi::libinput_event_get_touch_event(event) };
        if touch.is_null() {
            return None;
        }
        // SAFETY: the event is valid for this call.
        let device = unsafe { ffi::libinput_event_get_device(event) };
        if device.is_null() {
            return None;
        }
        // SAFETY: device is valid for this event.
        let id = unsafe { ffi::device_id(device) };
        let kind = match kind {
            ffi::LIBINPUT_EVENT_TOUCH_DOWN => TouchKind::Down,
            ffi::LIBINPUT_EVENT_TOUCH_MOTION => TouchKind::Motion,
            ffi::LIBINPUT_EVENT_TOUCH_UP => TouchKind::Up,
            _ => TouchKind::Cancel,
        };
        // SAFETY: touch is the matching typed event; slot queries are valid
        // for down, motion, up and cancel.
        let slot = unsafe {
            let slot = ffi::libinput_event_touch_get_slot(touch);
            if slot < 0 {
                ffi::libinput_event_touch_get_seat_slot(touch).max(0)
            } else {
                slot
            }
        };
        let mapping = self.router.translator.mapping();
        let position = touch_position(kind, mapping, |axis, size| {
            // SAFETY: coordinates are only queried for down and motion.
            unsafe {
                match axis {
                    TouchAxis::X => ffi::libinput_event_touch_get_x_transformed(touch, size),
                    TouchAxis::Y => ffi::libinput_event_touch_get_y_transformed(touch, size),
                }
            }
        });
        Some(NativeEvent::Touch {
            device: id,
            slot,
            kind,
            position,
        })
    }

    /// Drop queued native events without translating them. Used around
    /// suspend/resume so synthetic events cannot outlive their devices.
    fn discard_events(&mut self) {
        loop {
            // SAFETY: the context is valid and on this thread.
            let event = unsafe { ffi::libinput_get_event(self.context) };
            if event.is_null() {
                break;
            }
            // SAFETY: the event came from this context and is consumed once.
            unsafe { ffi::libinput_event_destroy(event) };
        }
    }

    fn suspend(&mut self) -> Vec<InputAction> {
        if self.router.is_suspended() {
            self.discard_events();
            return Vec::new();
        }
        // Any action decoded before this point belongs to the old generation
        // and must not reach GPUI after the cancellation below.
        self.delivery.invalidate();
        self.repeat.stop();
        // SAFETY: the context is valid and on this thread. Closes devices
        // through close_restricted.
        unsafe { ffi::libinput_suspend(self.context) };
        // libinput queues synthetic removal/frame events around suspend;
        // discard them instead of replaying them after resume.
        self.discard_events();
        self.router.suspend()
    }

    fn resume(&mut self) -> Result<Vec<InputAction>> {
        if !self.router.is_suspended() {
            return Ok(Vec::new());
        }
        let session = self
            .opener
            .try_borrow()
            .map(|opener| opener.session.clone())
            .map_err(|_| anyhow::anyhow!("seat opener is busy during resume"))?;
        session.check_active()?;
        // Anything still queued belongs to the suspended generation.
        self.discard_events();
        // SAFETY: the context is valid and on this thread.
        if unsafe { ffi::libinput_resume(self.context) } != 0 {
            bail!("libinput_resume failed");
        }
        self.router.resume();
        // Process the fresh device additions before the source is enabled.
        self.dispatch()
    }

    fn sync_hold(&mut self, inner: &Rc<RefCell<InputInner>>) {
        let deadline = self.router.hold_deadline();
        self.hold.sync(deadline, inner);
    }

    fn shutdown(&mut self) -> Vec<InputAction> {
        self.repeat.stop();
        if !self.router.is_suspended() {
            // Invalidate an outstanding batch even if shutdown races suspend.
            self.delivery.invalidate();
        }
        self.router.shutdown()
    }
}

/// One-shot calloop timer for the opt-in held-contact diagnostic.
///
/// It is re-armed only when the hold deadline changes; a stationary contact
/// therefore costs one timer, not a recurring frame. The timer callback takes
/// no backend borrow while the sink runs: it cancels through the router, drops
/// the borrow, then delivers.
struct HoldTimer {
    handle: LoopHandle<'static, ()>,
    token: Option<RegistrationToken>,
    deadline: Option<Instant>,
    generation: Rc<Cell<u64>>,
}

impl HoldTimer {
    fn new(handle: LoopHandle<'static, ()>) -> Self {
        Self {
            handle,
            token: None,
            deadline: None,
            generation: Rc::new(Cell::new(0)),
        }
    }

    fn sync(&mut self, deadline: Option<Instant>, inner: &Rc<RefCell<InputInner>>) {
        // Stationary jitter repeats the same deadline; leave the armed timer
        // alone instead of replacing it on every motion sample.
        if self.deadline == deadline && (deadline.is_none() || self.token.is_some()) {
            return;
        }
        self.deadline = deadline;
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        if let Some(token) = self.token.take() {
            self.handle.remove(token);
        }
        let Some(deadline) = deadline else {
            return;
        };
        let weak = Rc::downgrade(inner);
        let expected = self.generation.clone();
        match self
            .handle
            .insert_source(Timer::from_deadline(deadline), move |_, _, _| {
                if expected.get() == generation {
                    cancel_held(&weak);
                }
                TimeoutAction::Drop
            }) {
            Ok(token) => self.token = Some(token),
            Err(error) => log::error!("cannot register hold-cancel timer: {}", error.error),
        }
    }
}

/// Deliver the one-shot hold cancellation through the ordinary tracker path.
fn cancel_held(weak: &std::rc::Weak<RefCell<InputInner>>) {
    let Some(inner) = weak.upgrade() else {
        return;
    };
    let actions = {
        let mut host = match inner.try_borrow_mut() {
            Ok(host) => host,
            Err(_) => {
                log::error!("hold cancel re-entered the input backend");
                return;
            }
        };
        host.router.cancel_held_if_due(Instant::now())
    };
    deliver_actions(&inner, actions);
}

/// Read and deliver every event the libinput source has queued. Kept out of
/// the calloop closure so the source gate can always observe its exit.
fn handle_source_event(weak: &std::rc::Weak<RefCell<InputInner>>) -> PostAction {
    let Some(inner) = weak.upgrade() else {
        return PostAction::Continue;
    };
    let actions = match inner.try_borrow_mut() {
        Ok(mut inner) => match inner.dispatch() {
            Ok(actions) => actions,
            Err(error) => {
                log::error!("libinput dispatch failed: {error:#}");
                return PostAction::Continue;
            }
        },
        Err(_) => {
            log::error!("libinput dispatch re-entered");
            return PostAction::Continue;
        }
    };
    deliver_actions(&inner, actions);
    // The batch may have armed, moved or ended the opt-in hold. Keep the
    // one-shot timer in step after the sink has run.
    if let Ok(mut host) = inner.try_borrow_mut() {
        host.sync_hold(&inner);
    }
    PostAction::Continue
}

/// The pieces `deliver_actions` needs from the backend. Keeping this small
/// lets tests exercise re-entrant sinks without a live libinput context.
trait ActionHost {
    fn sink(&self) -> Rc<RefCell<dyn InputSink>>;
    fn start_repeat(&mut self, keycode: u32, keystroke: Keystroke);
    fn stop_repeat(&mut self, keycode: u32);
    fn stop_repeat_all(&mut self);
    fn delivery(&self) -> &Delivery;
    fn delivery_mut(&mut self) -> &mut Delivery;
    fn vt_callback(&self) -> Option<VtSwitchCallback>;
    /// Arm a claimed hold contact. Hosts without a touch backend ignore it.
    fn claim_hold(&mut self, _touch: gpui::TouchId, _now: Instant) -> Vec<InputAction> {
        Vec::new()
    }
}

impl ActionHost for InputInner {
    fn sink(&self) -> Rc<RefCell<dyn InputSink>> {
        self.sink.clone()
    }

    fn start_repeat(&mut self, keycode: u32, keystroke: Keystroke) {
        self.repeat.start(keycode, keystroke);
    }

    fn stop_repeat(&mut self, keycode: u32) {
        self.repeat.stop_if(keycode);
    }

    fn stop_repeat_all(&mut self) {
        self.repeat.stop();
    }

    fn delivery(&self) -> &Delivery {
        &self.delivery
    }

    fn delivery_mut(&mut self) -> &mut Delivery {
        &mut self.delivery
    }

    fn vt_callback(&self) -> Option<VtSwitchCallback> {
        self.vt.clone()
    }

    fn claim_hold(&mut self, touch: gpui::TouchId, _now: Instant) -> Vec<InputAction> {
        self.router.claim_hold(touch)
    }
}

/// One action tagged with the delivery generation it was decoded in.
struct QueuedAction {
    epoch: u64,
    action: InputAction,
}

/// One terminal event identity. A stale terminal action is rewritten as a
/// cancellation, so a cancellation already queued for the same contact or
/// button must not be delivered a second time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalKey {
    Touch(gpui::TouchId),
    Mouse(MouseButton),
}

/// Serializes delivery so a sink may synchronously suspend, resume or shut
/// down the backend without re-entering itself.
///
/// Suspend and shutdown bump the epoch: actions already decoded for the old
/// generation are discarded, while their cancellations are queued for the new
/// one and delivered after the sink returns. Terminal events from the old
/// generation are still delivered, but only as cancellations: the translator
/// may already have consumed them, and replaying an ordinary touch end or
/// click-counted release would activate the control under the pointer.
#[derive(Default)]
struct Delivery {
    epoch: u64,
    queue: VecDeque<QueuedAction>,
    draining: bool,
}

impl Delivery {
    fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// Queue actions. Returns true when the caller must drain the queue.
    fn enqueue(&mut self, actions: Vec<InputAction>) -> bool {
        if actions.is_empty() {
            return false;
        }
        let epoch = self.epoch;
        self.queue.extend(
            actions
                .into_iter()
                .map(|action| QueuedAction { epoch, action }),
        );
        if self.draining {
            false
        } else {
            self.draining = true;
            true
        }
    }

    /// Queue actions at the front, used by a claim made while its `Started`
    /// action is being delivered. They stay ahead of the rest of the batch.
    fn enqueue_front(&mut self, actions: Vec<InputAction>) {
        let epoch = self.epoch;
        for action in actions.into_iter().rev() {
            self.queue.push_front(QueuedAction { epoch, action });
        }
    }

    fn next(&mut self) -> Option<InputAction> {
        while let Some(queued) = self.queue.pop_front() {
            let action = if queued.epoch == self.epoch {
                queued.action
            } else {
                match cancelled_terminal(queued.action) {
                    Some(action) => action,
                    None => continue,
                }
            };
            if let Some(key) = terminal_key(&action) {
                self.discard_queued_terminal(key);
            }
            return Some(action);
        }
        self.draining = false;
        None
    }

    /// Drop terminals for the same contact or button that are still queued,
    /// until a new press/start begins another life. The delivered terminal
    /// already ended that state exactly once.
    fn discard_queued_terminal(&mut self, key: TerminalKey) {
        let mut restarted = false;
        self.queue.retain(|queued| {
            if restart_key(&queued.action) == Some(key) {
                restarted = true;
            }
            restarted || terminal_key(&queued.action) != Some(key)
        });
    }
}

/// Rewrite a terminal action from an invalidated generation so it still ends
/// the state the translator consumed, without activating anything.
fn cancelled_terminal(action: InputAction) -> Option<InputAction> {
    match action {
        InputAction::Platform(PlatformInput::Touch(mut event)) => match event.phase {
            gpui::TouchPhase::Ended => {
                // Keep the coordinates retained for this contact: GPUI still
                // ends the right touch, but as a cancellation.
                event.phase = gpui::TouchPhase::Cancelled;
                Some(InputAction::Platform(PlatformInput::Touch(event)))
            }
            gpui::TouchPhase::Cancelled => Some(InputAction::Platform(PlatformInput::Touch(event))),
            _ => None,
        },
        InputAction::Platform(PlatformInput::MouseUp(mut event)) => {
            // Match PointerState's cancelled release: outside the window and
            // with no click count, so GPUI cannot treat it as a click.
            event.position = CANCELLED_POINTER_POSITION;
            event.click_count = 0;
            Some(InputAction::Platform(PlatformInput::MouseUp(event)))
        }
        // A key up only ends held state and cannot activate.
        action @ InputAction::Platform(PlatformInput::KeyUp(_))
        | action @ InputAction::PreEdit(None) => Some(action),
        _ => None,
    }
}

fn terminal_key(action: &InputAction) -> Option<TerminalKey> {
    match action {
        InputAction::Platform(PlatformInput::Touch(event))
            if matches!(
                event.phase,
                gpui::TouchPhase::Ended | gpui::TouchPhase::Cancelled
            ) =>
        {
            Some(TerminalKey::Touch(event.id))
        }
        InputAction::Platform(PlatformInput::MouseUp(event)) => {
            Some(TerminalKey::Mouse(event.button))
        }
        _ => None,
    }
}

fn restart_key(action: &InputAction) -> Option<TerminalKey> {
    match action {
        InputAction::Platform(PlatformInput::Touch(event))
            if event.phase == gpui::TouchPhase::Started =>
        {
            Some(TerminalKey::Touch(event.id))
        }
        InputAction::Platform(PlatformInput::MouseDown(event)) => {
            Some(TerminalKey::Mouse(event.button))
        }
        _ => None,
    }
}

/// A stale release is reported outside the window, like PointerState's own
/// cancelled release.
const CANCELLED_POINTER_POSITION: Point<Pixels> = point(px(-1.0), px(-1.0));

/// Deliver one timer-driven repeat through the same queue as decoded input,
/// so teardown triggered synchronously by the repeat still delivers the
/// outstanding cancellation after the callback returns.
fn deliver_repeat<H: ActionHost>(host: &Rc<RefCell<H>>, input: PlatformInput) {
    deliver_actions(host, vec![InputAction::Platform(input)]);
}

/// Deliver actions without holding a backend borrow across a sink call.
fn deliver_actions<H: ActionHost>(host: &Rc<RefCell<H>>, actions: Vec<InputAction>) {
    let should_drain = match host.try_borrow_mut() {
        Ok(mut host) => host.delivery_mut().enqueue(actions),
        Err(_) => {
            log::error!("input backend re-entered; dropping events");
            return;
        }
    };
    if !should_drain {
        return;
    }
    loop {
        let next = match host.try_borrow_mut() {
            Ok(mut host) => host.delivery_mut().next(),
            Err(_) => {
                log::error!("input backend re-entered; dropping events");
                return;
            }
        };
        let Some(action) = next else {
            break;
        };
        deliver_action(host, action);
    }
}

fn deliver_action<H: ActionHost>(host: &Rc<RefCell<H>>, action: InputAction) {
    match action {
        InputAction::Platform(input) => {
            let claim_touch = match &input {
                PlatformInput::Touch(event) if event.phase == gpui::TouchPhase::Started => {
                    Some(event.id)
                }
                _ => None,
            };
            // Invalidate a held key's repeat in delivery order. A modifier
            // change decoded after a RepeatStart must stop that repeat, while
            // one decoded before it must let the later key repeat.
            if matches!(&input, PlatformInput::ModifiersChanged(_)) {
                match host.try_borrow_mut() {
                    Ok(mut host) => host.stop_repeat_all(),
                    Err(_) => log::error!("input backend re-entered; cannot stop repeat"),
                }
            }
            let sink = match host.try_borrow() {
                Ok(host) => host.sink(),
                Err(_) => {
                    log::error!("input backend re-entered; dropping event");
                    return;
                }
            };
            let delivered = match sink.try_borrow_mut() {
                Ok(mut sink) => {
                    sink.handle_input(input);
                    true
                }
                Err(_) => {
                    log::error!("input sink re-entered; dropping event");
                    false
                }
            };
            // The widget claimed this contact during delivery. Arm it now and
            // put the evidence immediately after the `Started` it describes.
            if delivered
                && let Some(touch) = claim_touch
                && crate::hold::take_claim()
                && let Ok(mut host) = host.try_borrow_mut()
            {
                let actions = host.claim_hold(touch, Instant::now());
                host.delivery_mut().enqueue_front(actions);
            }
        }
        InputAction::Hold(event) => crate::hold::emit(event),
        InputAction::PreEdit(text) => {
            let sink = match host.try_borrow() {
                Ok(host) => host.sink(),
                Err(_) => {
                    log::error!("input backend re-entered; dropping pre-edit");
                    return;
                }
            };
            match sink.try_borrow_mut() {
                Ok(mut sink) => sink.handle_preedit(text.as_deref()),
                Err(_) => log::error!("input sink re-entered; dropping pre-edit"),
            }
        }
        InputAction::RepeatStart { keycode, keystroke } => {
            if let Ok(mut host) = host.try_borrow_mut() {
                host.start_repeat(keycode, keystroke);
            }
        }
        InputAction::RepeatStop { keycode } => {
            if let Ok(mut host) = host.try_borrow_mut() {
                host.stop_repeat(keycode);
            }
        }
        InputAction::VtSwitch(session) => {
            let vt = match host.try_borrow() {
                Ok(host) => host.vt_callback(),
                Err(_) => None,
            };
            match vt {
                Some(callback) => match callback(session) {
                    Ok(()) => log::info!("requested VT {session}"),
                    Err(error) => log::error!("VT {session} switch failed: {error:#}"),
                },
                None => log::debug!("VT {session} requested but switching is not wired"),
            }
        }
    }
}

fn touch_position(
    kind: TouchKind,
    mapping: InputMapping,
    mut query: impl FnMut(TouchAxis, u32) -> f64,
) -> Option<Point<Pixels>> {
    // libinput documents coordinate queries as valid only for down and
    // motion. Terminal events keep the tracker's last coordinates instead.
    if !matches!(kind, TouchKind::Down | TouchKind::Motion) {
        return None;
    }
    let (width, height) = (
        mapping.width().round().max(1.) as u32,
        mapping.height().round().max(1.) as u32,
    );
    let x = query(TouchAxis::X, width);
    let y = query(TouchAxis::Y, height);
    (x.is_finite() && y.is_finite() && x >= 0. && y >= 0.)
        .then(|| point(px(x as f32), px(y as f32)))
}

/// libinput reports positive scroll values for down/right. GPUI's Linux
/// backend expects the opposite sign for both wheel and continuous axes.
fn scroll_axes(horizontal: f32, vertical: f32) -> (f32, f32) {
    (-horizontal, -vertical)
}

fn axis_v120(pointer: *mut ffi::libinput_event_pointer, axis: c_int) -> f32 {
    // SAFETY: pointer is a valid pointer event for this call.
    unsafe {
        if ffi::libinput_event_pointer_has_axis(pointer, axis) != 0 {
            ffi::libinput_event_pointer_get_scroll_value_v120(pointer, axis) as f32
        } else {
            0.
        }
    }
}

fn axis_value(pointer: *mut ffi::libinput_event_pointer, axis: c_int) -> f64 {
    // SAFETY: pointer is a valid pointer event for this call.
    unsafe {
        if ffi::libinput_event_pointer_has_axis(pointer, axis) != 0 {
            ffi::libinput_event_pointer_get_scroll_value(pointer, axis)
        } else {
            0.
        }
    }
}

/// The libseat-backed opener for libinput. Devices stay here until
/// `close_restricted`, so each fd is closed exactly once.
struct SeatOpener {
    session: Session,
    devices: HashMap<RawFd, SeatDevice>,
}

unsafe extern "C" fn open_restricted(
    path: *const c_char,
    flags: c_int,
    user_data: *mut c_void,
) -> c_int {
    // C callers cannot unwind: a panic here would cross the FFI boundary.
    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the pointer and flags come from libinput.
        unsafe { open_restricted_inner(path, flags, user_data) }
    })) {
        Ok(fd) => fd,
        Err(_) => {
            log::error!("panic in libinput open callback");
            -libc::EIO
        }
    }
}

unsafe fn open_restricted_inner(
    path: *const c_char,
    flags: c_int,
    user_data: *mut c_void,
) -> c_int {
    if path.is_null() || user_data.is_null() {
        return -libc::EINVAL;
    }
    // SAFETY: libinput passes back the user_data from context creation, which
    // points at the Rc<RefCell<SeatOpener>> allocation kept by InputInner.
    let opener = unsafe { &*user_data.cast::<RefCell<SeatOpener>>() };
    // Do not hold the RefCell borrow across the libseat call: a synchronous
    // seat event may invoke close_restricted again.
    let session = match opener.try_borrow() {
        Ok(opener) => opener.session.clone(),
        Err(_) => return -libc::EBUSY,
    };
    // SAFETY: libinput passes a NUL-terminated path.
    let path = unsafe { CStr::from_ptr(path) };
    let path = Path::new(std::ffi::OsStr::from_bytes(path.to_bytes()));
    match session.open_device(path) {
        Ok(device) => {
            let fd = device.as_fd().as_raw_fd();
            if let Err(errno) = configure_fd(fd, flags) {
                let _ = device.close();
                return -errno;
            }
            match opener.try_borrow_mut() {
                Ok(mut opener) => {
                    opener.devices.insert(fd, device);
                    fd
                }
                Err(_) => {
                    let _ = device.close();
                    -libc::EBUSY
                }
            }
        }
        Err(error) => {
            log::error!("libinput open {} denied: {error:#}", path.display());
            -errno_of(&error)
        }
    }
}

unsafe extern "C" fn close_restricted(fd: c_int, user_data: *mut c_void) {
    // No unwinding over FFI, and no borrow held while the device is released.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if user_data.is_null() {
            // SAFETY: no lease to release; the caller handed us the fd.
            unsafe { libc::close(fd) };
            return;
        }
        // SAFETY: same user_data contract as open_restricted.
        let opener = unsafe { &*user_data.cast::<RefCell<SeatOpener>>() };
        let device = match opener.try_borrow_mut() {
            Ok(mut opener) => opener.devices.remove(&fd),
            Err(_) => {
                log::error!("seat opener busy while closing libinput fd {fd}");
                return;
            }
        };
        match device {
            Some(device) => {
                if let Err(error) = device.close() {
                    log::error!("libseat close failed: {error:#}");
                }
            }
            None => {
                log::warn!("libinput closed an fd it did not open through libseat");
                // SAFETY: fall back to closing the descriptor once.
                unsafe { libc::close(fd) };
            }
        }
    }));
}

/// Apply the flags libinput asked for and guarantee nonblocking, close-on-exec
/// descriptors. Returns a positive errno on failure.
fn configure_fd(fd: RawFd, flags: c_int) -> Result<(), c_int> {
    // SAFETY: fd is an open descriptor owned by the caller.
    let status = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if status < 0 {
        return Err(last_errno());
    }
    let requested_access = flags & libc::O_ACCMODE;
    let current_access = status & libc::O_ACCMODE;
    let access_ok = match requested_access {
        libc::O_RDONLY => true,
        libc::O_WRONLY => current_access != libc::O_RDONLY,
        libc::O_RDWR => current_access == libc::O_RDWR,
        _ => false,
    };
    if !access_ok {
        return Err(libc::EBADF);
    }
    let status = status | libc::O_NONBLOCK;
    // SAFETY: fd is valid and status only changes status flags.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, status) } < 0 {
        return Err(last_errno());
    }
    // SAFETY: fd is valid.
    let descriptor = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if descriptor < 0 {
        return Err(last_errno());
    }
    // SAFETY: fd is valid and FD_CLOEXEC is a descriptor flag.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, descriptor | libc::FD_CLOEXEC) } < 0 {
        return Err(last_errno());
    }
    Ok(())
}

fn last_errno() -> c_int {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

fn errno_of(error: &anyhow::Error) -> c_int {
    error
        .chain()
        .find_map(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::raw_os_error)
        })
        .filter(|errno| *errno > 0)
        .unwrap_or(libc::EACCES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{MouseButton, TouchPhase, point, px};
    use std::time::{Duration, Instant};

    fn config(rotation: Rotation) -> InputConfig {
        InputConfig {
            mapping: InputMapping::new(100., 50., 1., rotation).unwrap(),
            keyboard: KeyboardOptions {
                repeat_delay: Duration::from_millis(1),
                repeat_hz: 1000,
                ..Default::default()
            },
            vt_switch: true,
            verify_hold: false,
        }
    }

    fn translator(rotation: Rotation) -> Translator {
        Translator::new(
            InputMapping::new(100., 50., 1., rotation).unwrap(),
            &config(rotation).keyboard,
            true,
        )
        .unwrap()
    }

    fn platform(actions: Vec<InputAction>) -> Vec<PlatformInput> {
        actions
            .into_iter()
            .filter_map(|action| match action {
                InputAction::Platform(input) => Some(input),
                _ => None,
            })
            .collect()
    }

    fn touch_events(actions: Vec<InputAction>) -> Vec<gpui::TouchEvent> {
        platform(actions)
            .into_iter()
            .filter_map(|input| match input {
                PlatformInput::Touch(event) => Some(event),
                _ => None,
            })
            .collect()
    }

    fn sample(
        device: u64,
        slot: i32,
        kind: TouchKind,
        position: Option<(f32, f32)>,
    ) -> TouchSample {
        TouchSample {
            device: DeviceId(device),
            slot,
            kind,
            position: position.map(|(x, y)| point(px(x), px(y))),
        }
    }

    #[test]
    fn touch_positions_are_mapped_once_and_lifetimes_end() {
        let mut translator = translator(Rotation::None);
        let down = touch_events(translator.touch(sample(1, 0, TouchKind::Down, Some((50., 25.)))));
        assert_eq!(down[0].phase, TouchPhase::Started);
        assert_eq!(down[0].position, point(px(50.), px(25.)));
        let moved =
            touch_events(translator.touch(sample(1, 0, TouchKind::Motion, Some((60., 30.)))));
        assert_eq!(moved[0].phase, TouchPhase::Moved);
        assert_eq!(moved[0].position, point(px(60.), px(30.)));
        // A position-less sample keeps the last coordinates.
        let last = touch_events(translator.touch(sample(1, 0, TouchKind::Motion, None)));
        assert_eq!(last[0].position, point(px(60.), px(30.)));
        let up = touch_events(translator.touch(sample(1, 0, TouchKind::Up, None)));
        assert_eq!(up[0].phase, TouchPhase::Ended);
        assert_eq!(up[0].position, point(px(60.), px(30.)));
        // Late events after the end are discarded.
        assert!(
            translator
                .touch(sample(1, 0, TouchKind::Motion, Some((70., 35.))))
                .is_empty()
        );
        assert!(
            translator
                .touch(sample(1, 0, TouchKind::Up, Some((70., 35.))))
                .is_empty()
        );
    }

    #[test]
    fn two_contacts_get_distinct_ids_and_cancel_exactly_once() {
        let mut translator = translator(Rotation::None);
        let first = touch_events(translator.touch(sample(1, 0, TouchKind::Down, Some((10., 10.)))));
        let second =
            touch_events(translator.touch(sample(1, 1, TouchKind::Down, Some((20., 20.)))));
        assert_ne!(first[0].id, second[0].id);
        let cancelled = touch_events(translator.cancel_all());
        assert_eq!(cancelled.len(), 2);
        assert!(
            cancelled
                .iter()
                .all(|event| event.phase == TouchPhase::Cancelled)
        );
        assert!(touch_events(translator.cancel_all()).is_empty());
        // A contact that arrives after cancellation starts fresh.
        let again = touch_events(translator.touch(sample(1, 0, TouchKind::Down, Some((10., 10.)))));
        assert_ne!(again[0].id, first[0].id);
        assert_ne!(again[0].id, second[0].id);
    }

    #[test]
    fn device_removal_cancels_only_that_device() {
        let mut translator = translator(Rotation::None);
        translator.touch(sample(1, 0, TouchKind::Down, Some((10., 10.))));
        translator.touch(sample(2, 0, TouchKind::Down, Some((20., 20.))));
        let cancelled = touch_events(translator.touch_cancel_device(DeviceId(1)));
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].phase, TouchPhase::Cancelled);
        assert!(touch_events(translator.touch_cancel_device(DeviceId(1))).is_empty());
        assert_eq!(touch_events(translator.cancel_all()).len(), 1);
    }

    #[test]
    fn rotation_applies_to_touch_pointer_and_scroll() {
        let mut translator = translator(Rotation::Clockwise90);
        let down = touch_events(translator.touch(sample(1, 0, TouchKind::Down, Some((0., 0.)))));
        // 100 x 50 rotated clockwise: top-left becomes top-right (50, 0).
        assert_eq!(down[0].position, point(px(50.), px(0.)));
        let moved = platform(translator.pointer_motion(10., 0.));
        let PlatformInput::MouseMove(event) = &moved[0] else {
            panic!("expected mouse move")
        };
        // A rightward delta rotates to downward from the origin.
        assert_eq!(event.position, point(px(0.), px(10.)));
        let scroll = platform(translator.pointer_scroll_wheel(0., 120.));
        let PlatformInput::Scroll(event) = &scroll[0] else {
            panic!("expected scroll")
        };
        match event.delta {
            gpui::ScrollDelta::Lines(delta) => assert!(delta.x < 0. && delta.y == 0.),
            _ => panic!("expected lines"),
        }
    }

    #[test]
    fn mapping_change_reclamps_the_pointer() {
        let mut translator = translator(Rotation::None);
        translator.pointer_motion(1000., 1000.);
        assert_eq!(translator.pointer.position(), point(px(100.), px(50.)));
        translator.set_mapping(InputMapping::new(100., 50., 2., Rotation::None).unwrap());
        assert_eq!(translator.pointer.position(), point(px(50.), px(25.)));
    }

    #[test]
    fn pointer_buttons_and_motion_reach_gpui() {
        let mut translator = translator(Rotation::None);
        let now = Instant::now();
        let down = platform(translator.pointer_button(pointer::BTN_LEFT, true, now));
        assert!(matches!(&down[0], PlatformInput::MouseDown(event) if event.click_count == 1));
        let moved = platform(translator.pointer_motion(5., 5.));
        assert!(
            matches!(&moved[0], PlatformInput::MouseMove(event) if event.pressed_button == Some(MouseButton::Left))
        );
        let up = platform(translator.pointer_button(pointer::BTN_LEFT, false, now));
        assert!(matches!(&up[0], PlatformInput::MouseUp(event) if event.click_count == 1));
        // Unknown buttons are ignored.
        assert!(translator.pointer_button(0x999, true, now).is_empty());
    }

    #[test]
    fn keyboard_vt_action_is_routed_not_dispatched() {
        let mut translator = translator(Rotation::None);
        translator.key(29, true); // ctrl
        translator.key(56, true); // alt
        let actions = translator.key(60, true); // F2
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, InputAction::VtSwitch(2)))
        );
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, InputAction::Platform(PlatformInput::KeyDown(_))))
        );
        let release = translator.key(60, false);
        assert!(
            !release
                .iter()
                .any(|action| matches!(action, InputAction::Platform(PlatformInput::KeyUp(_))))
        );
    }

    #[test]
    fn cancelling_releases_pointer_and_modifiers_once() {
        let mut translator = translator(Rotation::None);
        let now = Instant::now();
        translator.key(42, true); // shift
        translator.pointer_button(pointer::BTN_LEFT, true, now);
        let first = translator.cancel_all();
        assert!(
            first
                .iter()
                .any(|action| matches!(action, InputAction::Platform(PlatformInput::MouseUp(_))))
        );
        assert!(first.iter().any(|action| matches!(
            action,
            InputAction::Platform(PlatformInput::ModifiersChanged(_))
        )));
        let second = translator.cancel_all();
        assert!(
            !second
                .iter()
                .any(|action| matches!(action, InputAction::Platform(PlatformInput::MouseUp(_))))
        );
        assert!(!second.iter().any(|action| matches!(
            action,
            InputAction::Platform(PlatformInput::ModifiersChanged(_))
        )));
    }

    #[test]
    fn mapping_constructor_is_validated() {
        assert!(InputMapping::new(0., 50., 1., Rotation::None).is_err());
        assert!(InputMapping::new(100., 50., 0., Rotation::None).is_err());
    }
    pub(super) fn router() -> Router {
        Router::new(translator(Rotation::None))
    }

    fn hold_router() -> Router {
        Router::with_hold(translator(Rotation::None), true)
    }

    fn touch_at(
        router: &mut Router,
        now: Instant,
        kind: TouchKind,
        position: Option<(f32, f32)>,
    ) -> Vec<InputAction> {
        let mut actions = router.handle_at(
            NativeEvent::Touch {
                device: 1,
                slot: 0,
                kind,
                position: position.map(|(x, y)| point(px(x), px(y))),
            },
            now,
        );
        // Mirror the production handshake: a claimed down arms the hold.
        if kind == TouchKind::Down
            && let Some(id) = actions.iter().find_map(|action| match action {
                InputAction::Platform(PlatformInput::Touch(event))
                    if event.phase == TouchPhase::Started =>
                {
                    Some(event.id)
                }
                _ => None,
            })
        {
            actions.extend(router.claim_hold(id));
        }
        actions
    }

    #[test]
    fn hold_cancel_uses_the_production_touch_path_once_then_recovers_fresh() {
        let t0 = Instant::now();
        let mut router = hold_router();
        add_device(&mut router, 1, false, false, true);

        let down = touch_events(touch_at(&mut router, t0, TouchKind::Down, Some((10., 10.))));
        assert_eq!(down[0].phase, TouchPhase::Started);
        let first = down[0].id;

        // Not due before the hold interval, even with a tiny stationary jitter.
        touch_at(
            &mut router,
            t0 + Duration::from_millis(500),
            TouchKind::Motion,
            Some((12., 11.)),
        );
        assert!(
            router
                .cancel_held_if_due(t0 + Duration::from_millis(1_900))
                .is_empty()
        );

        let cancelled = touch_events(router.cancel_held_if_due(t0 + Duration::from_millis(2_000)));
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].phase, TouchPhase::Cancelled);
        assert_eq!(cancelled[0].id, first);
        // The deadline is one-shot.
        assert!(
            router
                .cancel_held_if_due(t0 + Duration::from_secs(5))
                .is_empty()
        );

        // Stale motion and up from the cancelled contact reach no widget;
        // the physical up is reported as hold evidence instead.
        assert!(
            touch_at(
                &mut router,
                t0 + Duration::from_millis(2_100),
                TouchKind::Motion,
                Some((20., 20.)),
            )
            .is_empty()
        );
        let late_up = touch_at(
            &mut router,
            t0 + Duration::from_millis(2_100),
            TouchKind::Up,
            Some((20., 20.)),
        );
        assert!(touch_events(late_up.clone()).is_empty());
        assert!(
            late_up
                .iter()
                .any(|action| matches!(action, InputAction::Hold(HoldEvent::Lifted { hold: 1 })))
        );

        // The next contact is independent, has a fresh id and ends normally.
        let again = touch_events(touch_at(
            &mut router,
            t0 + Duration::from_millis(2_200),
            TouchKind::Down,
            Some((10., 10.)),
        ));
        assert!(again[0].id > first);
        let ended = touch_events(touch_at(
            &mut router,
            t0 + Duration::from_millis(2_300),
            TouchKind::Up,
            Some((10., 10.)),
        ));
        assert_eq!(ended[0].phase, TouchPhase::Ended);
        assert_eq!(ended[0].id, again[0].id);
    }

    #[test]
    fn hold_injection_cancels_only_the_held_contact_once_and_waits_for_its_up() {
        let t0 = Instant::now();
        let mut router = hold_router();
        add_device(&mut router, 1, false, false, true);
        add_device(&mut router, 2, false, false, true);
        let held = touch_events(touch_at(&mut router, t0, TouchKind::Down, Some((10., 10.))));
        let other = touch_events(router.handle_at(
            NativeEvent::Touch {
                device: 2,
                slot: 0,
                kind: TouchKind::Down,
                position: Some(point(px(90.), px(90.))),
            },
            t0,
        ));
        assert_eq!(held.len(), 1);
        assert_eq!(other.len(), 1);

        // The timer cancels exactly the held contact, never the second one.
        let cancelled = touch_events(router.cancel_held_if_due(t0 + Duration::from_secs(2)));
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].id, held[0].id);
        assert_eq!(cancelled[0].phase, TouchPhase::Cancelled);
        // Permanent disarm: a repeated deadline cannot cancel anything.
        assert!(
            router
                .cancel_held_if_due(t0 + Duration::from_secs(5))
                .is_empty()
        );

        // The second contact still moves and ends normally.
        let moved = touch_events(router.handle_at(
            NativeEvent::Touch {
                device: 2,
                slot: 0,
                kind: TouchKind::Motion,
                position: Some(point(px(95.), px(95.))),
            },
            t0 + Duration::from_millis(2_100),
        ));
        assert_eq!(moved[0].phase, TouchPhase::Moved);
        assert_eq!(moved[0].id, other[0].id);
        let ended = touch_events(router.handle_at(
            NativeEvent::Touch {
                device: 2,
                slot: 0,
                kind: TouchKind::Up,
                position: None,
            },
            t0 + Duration::from_millis(2_200),
        ));
        assert_eq!(ended[0].phase, TouchPhase::Ended);

        // The stale physical up of the injected contact reaches no widget.
        let late_up = touch_at(
            &mut router,
            t0 + Duration::from_millis(2_300),
            TouchKind::Up,
            Some((10., 10.)),
        );
        assert!(touch_events(late_up.clone()).is_empty());
        assert!(
            late_up
                .iter()
                .any(|action| matches!(action, InputAction::Hold(HoldEvent::Lifted { hold: 1 })))
        );
    }

    #[test]
    fn early_release_disarms_the_hold_and_a_late_up_cannot_rearm_it() {
        let t0 = Instant::now();
        let mut router = hold_router();
        add_device(&mut router, 1, false, false, true);
        touch_at(&mut router, t0, TouchKind::Down, Some((10., 10.)));
        let ended = touch_events(touch_at(
            &mut router,
            t0 + Duration::from_millis(400),
            TouchKind::Up,
            Some((10., 10.)),
        ));
        assert_eq!(ended[0].phase, TouchPhase::Ended);

        assert!(
            router
                .cancel_held_if_due(t0 + Duration::from_secs(4))
                .is_empty()
        );
        // Late motion/up for the old contact does not start a new hold.
        touch_at(
            &mut router,
            t0 + Duration::from_secs(4),
            TouchKind::Motion,
            Some((30., 30.)),
        );
        touch_at(
            &mut router,
            t0 + Duration::from_secs(4),
            TouchKind::Up,
            Some((30., 30.)),
        );
        assert!(
            router
                .cancel_held_if_due(t0 + Duration::from_secs(6))
                .is_empty()
        );
    }

    #[test]
    fn real_motion_restarts_the_hold_and_suspension_disarms_it() {
        let t0 = Instant::now();
        let mut router = hold_router();
        add_device(&mut router, 1, false, false, true);
        touch_at(&mut router, t0, TouchKind::Down, Some((10., 10.)));
        touch_at(
            &mut router,
            t0 + Duration::from_millis(500),
            TouchKind::Motion,
            Some((100., 10.)),
        );
        // The original 2 s deadline no longer applies.
        assert!(
            router
                .cancel_held_if_due(t0 + Duration::from_millis(2_000))
                .is_empty()
        );
        let cancelled = touch_events(router.cancel_held_if_due(t0 + Duration::from_millis(2_500)));
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].phase, TouchPhase::Cancelled);

        // A fresh hold is disarmed by a seat suspension, whose own cancel is
        // the only terminal event.
        touch_at(
            &mut router,
            t0 + Duration::from_millis(3_000),
            TouchKind::Down,
            Some((10., 10.)),
        );
        let suspended = touch_events(router.suspend());
        assert!(
            suspended
                .iter()
                .any(|event| event.phase == TouchPhase::Cancelled)
        );
        assert!(
            router
                .cancel_held_if_due(t0 + Duration::from_secs(9))
                .is_empty()
        );
    }

    #[test]
    fn hold_evidence_is_serialized_with_platform_actions_and_a_lift_stays_last() {
        let t0 = Instant::now();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let hold_seen = seen.clone();
        crate::hold::observe(move |event| {
            hold_seen.borrow_mut().push(format!("hold:{event:?}"));
        });

        let host = Rc::new(RefCell::new(RouterHost::new()));
        host.borrow_mut().router = hold_router();
        add_device(&mut host.borrow_mut().router, 1, false, false, true);
        let sink_seen = seen.clone();
        let sink: Rc<RefCell<dyn InputSink>> =
            Rc::new(RefCell::new(move |input: PlatformInput| {
                let PlatformInput::Touch(event) = &input else {
                    return;
                };
                sink_seen
                    .borrow_mut()
                    .push(format!("touch:{:?}", event.phase));
                if event.phase == TouchPhase::Started {
                    // The panel's explicit claim handshake.
                    crate::hold::claim();
                }
            }));
        host.borrow_mut().sink = Some(sink);

        let down = host.borrow_mut().router.handle_at(
            NativeEvent::Touch {
                device: 1,
                slot: 0,
                kind: TouchKind::Down,
                position: Some(point(px(10.), px(10.))),
            },
            t0,
        );
        deliver_actions(&host, down);

        let injected = host
            .borrow_mut()
            .router
            .cancel_held_if_due(t0 + Duration::from_secs(2));
        deliver_actions(&host, injected);

        // One batch: a second finger down, its up, then the original up. The
        // lift has no platform action and must not overtake the earlier
        // contact in the evidence stream.
        let batch = {
            let mut host = host.borrow_mut();
            process_batch(
                &mut host.router,
                vec![
                    NativeEvent::Touch {
                        device: 1,
                        slot: 1,
                        kind: TouchKind::Down,
                        position: Some(point(px(90.), px(90.))),
                    },
                    NativeEvent::Touch {
                        device: 1,
                        slot: 1,
                        kind: TouchKind::Up,
                        position: Some(point(px(90.), px(90.))),
                    },
                    NativeEvent::Touch {
                        device: 1,
                        slot: 0,
                        kind: TouchKind::Up,
                        position: None,
                    },
                ],
            )
        };
        deliver_actions(&host, batch);
        crate::hold::clear();

        assert_eq!(
            *seen.borrow(),
            [
                "touch:Started".to_string(),
                "hold:Armed { hold: 1 }".to_string(),
                "hold:Injected { hold: 1 }".to_string(),
                "touch:Cancelled".to_string(),
                "touch:Started".to_string(),
                "touch:Ended".to_string(),
                "hold:Lifted { hold: 1 }".to_string(),
            ]
        );
    }

    pub(super) fn add_device(
        router: &mut Router,
        id: u64,
        keyboard: bool,
        pointer: bool,
        touch: bool,
    ) {
        let actions = router.handle(NativeEvent::DeviceAdded {
            id,
            info: DeviceInfo::new(
                format!("event{id}"),
                format!("mock device {id}"),
                keyboard,
                pointer,
                touch,
            ),
        });
        assert!(actions.is_empty());
    }

    #[test]
    fn touch_decoder_queries_coordinates_only_while_a_contact_can_move() {
        let mapping = InputMapping::new(100., 50., 1., Rotation::None).unwrap();
        let mut queried = Vec::new();
        let down = touch_position(TouchKind::Down, mapping, |axis, _| {
            queried.push(axis);
            if axis == TouchAxis::X { 10. } else { 20. }
        });
        assert_eq!(down, Some(point(px(10.), px(20.))));
        assert_eq!(queried, [TouchAxis::X, TouchAxis::Y]);

        queried.clear();
        let moved = touch_position(TouchKind::Motion, mapping, |axis, _| {
            queried.push(axis);
            if axis == TouchAxis::X { 65. } else { 30. }
        });
        assert_eq!(moved, Some(point(px(65.), px(30.))));
        assert_eq!(queried, [TouchAxis::X, TouchAxis::Y]);

        for kind in [TouchKind::Up, TouchKind::Cancel] {
            queried.clear();
            let position = touch_position(kind, mapping, |axis, _| {
                queried.push(axis);
                1.
            });
            assert_eq!(position, None);
            assert!(queried.is_empty(), "{kind:?} queried coordinates");
        }

        // DOWN/MOTION/UP through the tracker keeps the last valid position.
        let mut tracker = TouchTracker::default();
        tracker.handle(TouchSample {
            device: DeviceId(1),
            slot: 0,
            kind: TouchKind::Down,
            position: down,
        });
        tracker.handle(TouchSample {
            device: DeviceId(1),
            slot: 0,
            kind: TouchKind::Motion,
            position: moved,
        });
        let up = tracker.handle(TouchSample {
            device: DeviceId(1),
            slot: 0,
            kind: TouchKind::Up,
            position: None,
        });
        assert_eq!(up[0].position, point(px(65.), px(30.)));
        assert_eq!(up[0].phase, TouchPhase::Ended);
    }

    #[test]
    fn touch_cancel_targets_one_slot_through_the_router() {
        let mut router = router();
        add_device(&mut router, 7, false, false, true);
        let first = touch_events(router.handle(NativeEvent::Touch {
            device: 7,
            slot: 0,
            kind: TouchKind::Down,
            position: Some(point(px(10.), px(10.))),
        }));
        let second = touch_events(router.handle(NativeEvent::Touch {
            device: 7,
            slot: 1,
            kind: TouchKind::Down,
            position: Some(point(px(20.), px(20.))),
        }));
        let cancelled = touch_events(router.handle(NativeEvent::Touch {
            device: 7,
            slot: 1,
            kind: TouchKind::Cancel,
            position: None,
        }));
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].id, second[0].id);
        assert_eq!(cancelled[0].phase, TouchPhase::Cancelled);
        // The first contact is untouched and can still end normally.
        let up = touch_events(router.handle(NativeEvent::Touch {
            device: 7,
            slot: 0,
            kind: TouchKind::Up,
            position: None,
        }));
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].id, first[0].id);
        assert_eq!(up[0].phase, TouchPhase::Ended);
    }

    #[test]
    fn libinput_scroll_axes_are_negated_for_gpui() {
        assert_eq!(scroll_axes(120., -240.), (-120., 240.));
        assert_eq!(scroll_axes(0., 0.), (0., 0.));
    }

    #[test]
    fn removing_one_device_releases_only_its_pointer_and_keys() {
        let mut router = router();
        add_device(&mut router, 1, true, true, false);
        add_device(&mut router, 2, true, true, false);
        let now = Instant::now();
        router.handle(NativeEvent::PointerButton {
            device: 1,
            button: pointer::BTN_LEFT,
            pressed: true,
            time: now,
        });
        router.handle(NativeEvent::PointerButton {
            device: 2,
            button: pointer::BTN_RIGHT,
            pressed: true,
            time: now,
        });
        router.handle(NativeEvent::Key {
            device: 1,
            keycode: 30, // KEY_A
            pressed: true,
        });
        router.handle(NativeEvent::Key {
            device: 2,
            keycode: 48, // KEY_B
            pressed: true,
        });

        let inputs = platform(router.handle(NativeEvent::DeviceRemoved { id: 1 }));
        let released: Vec<_> = inputs
            .iter()
            .filter_map(|input| match input {
                PlatformInput::MouseUp(event) => Some(event.button),
                _ => None,
            })
            .collect();
        assert_eq!(released, [MouseButton::Left]);
        let key_ups: Vec<_> = inputs
            .iter()
            .filter_map(|input| match input {
                PlatformInput::KeyUp(event) => Some(event.keystroke.key.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(key_ups, ["a"]);

        // Device 2 still owns its right button and key.
        let moved = platform(router.handle(NativeEvent::PointerMotion {
            device: 2,
            dx: 1.,
            dy: 1.,
        }));
        assert!(matches!(
            &moved[0],
            PlatformInput::MouseMove(event)
                if event.pressed_button == Some(MouseButton::Right)
        ));
        let b_up = platform(router.handle(NativeEvent::Key {
            device: 2,
            keycode: 48,
            pressed: false,
        }));
        assert!(b_up.iter().any(
            |input| matches!(input, PlatformInput::KeyUp(event) if event.keystroke.key == "b")
        ));
    }

    #[test]
    fn suspend_cancels_once_and_ignores_late_events_until_resume() {
        let mut router = router();
        add_device(&mut router, 9, true, true, true);
        let now = Instant::now();
        router.handle(NativeEvent::Key {
            device: 9,
            keycode: 30,
            pressed: true,
        });
        router.handle(NativeEvent::PointerButton {
            device: 9,
            button: pointer::BTN_LEFT,
            pressed: true,
            time: now,
        });
        router.handle(NativeEvent::Touch {
            device: 9,
            slot: 0,
            kind: TouchKind::Down,
            position: Some(point(px(5.), px(5.))),
        });

        let cancelled = platform(router.suspend());
        assert!(
            cancelled
                .iter()
                .any(|input| matches!(input, PlatformInput::MouseUp(_)))
        );
        assert!(
            cancelled
                .iter()
                .any(|input| matches!(input, PlatformInput::KeyUp(_)))
        );
        assert!(
            cancelled
                .iter()
                .any(|input| matches!(input, PlatformInput::Touch(event) if event.phase == TouchPhase::Cancelled))
        );
        assert!(router.is_suspended());
        assert!(router.suspend().is_empty());

        // Queued events from the suspended generation cannot reach GPUI.
        assert!(
            router
                .handle(NativeEvent::Key {
                    device: 9,
                    keycode: 30,
                    pressed: true,
                })
                .is_empty()
        );
        assert!(
            router
                .handle(NativeEvent::PointerMotion {
                    device: 9,
                    dx: 1.,
                    dy: 1.,
                })
                .is_empty()
        );
        assert!(
            router
                .handle(NativeEvent::Touch {
                    device: 9,
                    slot: 0,
                    kind: TouchKind::Motion,
                    position: Some(point(px(6.), px(6.))),
                })
                .is_empty()
        );

        router.resume();
        add_device(&mut router, 10, false, false, true);
        let fresh = touch_events(router.handle(NativeEvent::Touch {
            device: 10,
            slot: 0,
            kind: TouchKind::Down,
            position: Some(point(px(1.), px(2.))),
        }));
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].phase, TouchPhase::Started);
    }

    #[test]
    fn sink_can_suspend_synchronously_without_a_reentrant_borrow() {
        let router = Rc::new(RefCell::new(router()));
        add_device(&mut router.borrow_mut(), 1, false, true, false);
        router.borrow_mut().handle(NativeEvent::PointerButton {
            device: 1,
            button: pointer::BTN_LEFT,
            pressed: true,
            time: Instant::now(),
        });

        let reentered = Rc::new(std::cell::Cell::new(0));
        let sink_router = router.clone();
        let sink_count = reentered.clone();
        let sink: Rc<RefCell<dyn InputSink>> =
            Rc::new(RefCell::new(move |input: PlatformInput| {
                if matches!(input, PlatformInput::MouseUp(_)) {
                    // The outer suspend already dropped its borrow before
                    // delivering this action, so this must not panic.
                    let actions = sink_router.borrow_mut().suspend();
                    assert!(actions.is_empty());
                    sink_count.set(sink_count.get() + 1);
                }
            }));

        let actions = router.borrow_mut().suspend();
        for action in actions {
            if let InputAction::Platform(input) = action {
                sink.borrow_mut().handle_input(input);
            }
        }
        assert_eq!(reentered.get(), 1);
        assert!(router.borrow().is_suspended());
    }
    #[test]
    fn a_second_pointer_cannot_release_a_button_it_does_not_own() {
        let mut router = router();
        add_device(&mut router, 1, false, true, false);
        add_device(&mut router, 2, false, true, false);
        let now = Instant::now();
        let first = platform(router.handle(NativeEvent::PointerButton {
            device: 1,
            button: pointer::BTN_LEFT,
            pressed: true,
            time: now,
        }));
        assert!(matches!(&first[0], PlatformInput::MouseDown(_)));
        // The seat already reports left as pressed, so the second device
        // gets no down event and must not own the release.
        assert!(
            router
                .handle(NativeEvent::PointerButton {
                    device: 2,
                    button: pointer::BTN_LEFT,
                    pressed: true,
                    time: now,
                })
                .is_empty()
        );
        assert!(
            router
                .handle(NativeEvent::PointerButton {
                    device: 2,
                    button: pointer::BTN_LEFT,
                    pressed: false,
                    time: now,
                })
                .is_empty()
        );
        let moved = platform(router.handle(NativeEvent::PointerMotion {
            device: 1,
            dx: 1.,
            dy: 1.,
        }));
        assert!(matches!(
            &moved[0],
            PlatformInput::MouseMove(event)
                if event.pressed_button == Some(MouseButton::Left)
        ));
        let released = platform(router.handle(NativeEvent::PointerButton {
            device: 1,
            button: pointer::BTN_LEFT,
            pressed: false,
            time: now,
        }));
        assert!(matches!(&released[0], PlatformInput::MouseUp(_)));
    }
    struct TestHost {
        sink: Option<Rc<RefCell<dyn InputSink>>>,
        repeats: Vec<u32>,
        stops: Vec<u32>,
        delivery: Delivery,
    }

    impl ActionHost for TestHost {
        fn sink(&self) -> Rc<RefCell<dyn InputSink>> {
            self.sink.clone().expect("test sink")
        }

        fn start_repeat(&mut self, keycode: u32, _keystroke: Keystroke) {
            self.repeats.push(keycode);
        }

        fn stop_repeat(&mut self, keycode: u32) {
            self.stops.push(keycode);
        }

        fn stop_repeat_all(&mut self) {
            self.stops.push(0);
        }

        fn delivery(&self) -> &Delivery {
            &self.delivery
        }

        fn delivery_mut(&mut self) -> &mut Delivery {
            &mut self.delivery
        }

        fn vt_callback(&self) -> Option<VtSwitchCallback> {
            None
        }
    }

    #[test]
    fn deliver_actions_allows_synchronous_teardown_from_the_sink() {
        let host = Rc::new(RefCell::new(TestHost {
            sink: None,
            repeats: Vec::new(),
            stops: Vec::new(),
            delivery: Delivery::default(),
        }));
        let weak = Rc::downgrade(&host);
        let sink: Rc<RefCell<dyn InputSink>> =
            Rc::new(RefCell::new(move |input: PlatformInput| {
                if matches!(input, PlatformInput::MouseUp(_)) {
                    // This runs while deliver_actions is delivering, after it
                    // dropped the backend borrow. Re-borrowing must succeed.
                    if let Some(host) = weak.upgrade() {
                        host.borrow_mut().stops.push(999);
                    }
                }
            }));
        host.borrow_mut().sink = Some(sink);

        deliver_actions(
            &host,
            vec![InputAction::Platform(PlatformInput::MouseUp(
                gpui::MouseUpEvent {
                    button: MouseButton::Left,
                    position: point(px(0.), px(0.)),
                    modifiers: Modifiers::default(),
                    click_count: 0,
                },
            ))],
        );

        assert_eq!(host.borrow().stops, [999]);
    }

    struct RouterHost {
        router: Router,
        delivery: Delivery,
        sink: Option<Rc<RefCell<dyn InputSink>>>,
        stops: Vec<u32>,
    }

    impl RouterHost {
        fn new() -> Self {
            Self {
                router: router(),
                delivery: Delivery::default(),
                sink: None,
                stops: Vec::new(),
            }
        }
    }

    impl ActionHost for RouterHost {
        fn sink(&self) -> Rc<RefCell<dyn InputSink>> {
            self.sink.clone().expect("test sink")
        }

        fn start_repeat(&mut self, _keycode: u32, _keystroke: Keystroke) {}

        fn stop_repeat(&mut self, keycode: u32) {
            self.stops.push(keycode);
        }

        fn stop_repeat_all(&mut self) {
            self.stops.push(0);
        }

        fn delivery(&self) -> &Delivery {
            &self.delivery
        }

        fn delivery_mut(&mut self) -> &mut Delivery {
            &mut self.delivery
        }

        fn vt_callback(&self) -> Option<VtSwitchCallback> {
            None
        }

        fn claim_hold(&mut self, touch: gpui::TouchId, _now: Instant) -> Vec<InputAction> {
            self.router.claim_hold(touch)
        }
    }

    fn touch_phases(input: &PlatformInput) -> Option<TouchPhase> {
        match input {
            PlatformInput::Touch(event) => Some(event.phase),
            _ => None,
        }
    }

    /// Mirrors the production suspend ordering: invalidate the outstanding
    /// batch, cancel translated state, then queue the cancellations.
    fn suspend_host(host: &Rc<RefCell<RouterHost>>) {
        let actions = {
            let mut host = host.borrow_mut();
            host.delivery.invalidate();
            host.router.suspend()
        };
        deliver_actions(host, actions);
    }

    fn shutdown_host(host: &Rc<RefCell<RouterHost>>) {
        let actions = {
            let mut host = host.borrow_mut();
            if !host.router.is_suspended() {
                host.delivery.invalidate();
            }
            host.router.shutdown()
        };
        deliver_actions(host, actions);
    }

    #[test]
    fn sink_suspend_on_started_drops_stale_moved_and_delivers_cancelled() {
        let host = Rc::new(RefCell::new(RouterHost::new()));
        add_device(&mut host.borrow_mut().router, 1, false, false, true);
        let mut actions = host.borrow_mut().router.handle(NativeEvent::Touch {
            device: 1,
            slot: 0,
            kind: TouchKind::Down,
            position: Some(point(px(10.), px(10.))),
        });
        actions.extend(host.borrow_mut().router.handle(NativeEvent::Touch {
            device: 1,
            slot: 0,
            kind: TouchKind::Motion,
            position: Some(point(px(20.), px(20.))),
        }));

        let seen = Rc::new(RefCell::new(Vec::new()));
        let seen_sink = seen.clone();
        let weak = Rc::downgrade(&host);
        let sink: Rc<RefCell<dyn InputSink>> =
            Rc::new(RefCell::new(move |input: PlatformInput| {
                let phase = touch_phases(&input);
                seen_sink.borrow_mut().push(phase);
                if phase == Some(TouchPhase::Started)
                    && let Some(host) = weak.upgrade()
                {
                    // The sink is still borrowed here, so the nested
                    // cancellation can only be queued.
                    suspend_host(&host);
                }
            }));
        host.borrow_mut().sink = Some(sink);

        deliver_actions(&host, actions);

        assert_eq!(
            seen.borrow().as_slice(),
            [Some(TouchPhase::Started), Some(TouchPhase::Cancelled)]
        );
        assert!(host.borrow().router.is_suspended());
    }

    #[test]
    fn stale_touch_end_is_cancelled_at_retained_position() {
        for shutdown in [false, true] {
            let host = Rc::new(RefCell::new(RouterHost::new()));
            add_device(&mut host.borrow_mut().router, 1, false, false, true);
            let mut actions = host.borrow_mut().router.handle(NativeEvent::Touch {
                device: 1,
                slot: 0,
                kind: TouchKind::Down,
                position: Some(point(px(10.), px(10.))),
            });
            actions.extend(host.borrow_mut().router.handle(NativeEvent::Touch {
                device: 1,
                slot: 0,
                kind: TouchKind::Up,
                position: None,
            }));

            let seen = Rc::new(RefCell::new(Vec::new()));
            let seen_sink = seen.clone();
            let weak = Rc::downgrade(&host);
            let sink: Rc<RefCell<dyn InputSink>> =
                Rc::new(RefCell::new(move |input: PlatformInput| {
                    let PlatformInput::Touch(event) = input else {
                        return;
                    };
                    seen_sink.borrow_mut().push(event.clone());
                    if event.phase == TouchPhase::Started
                        && let Some(host) = weak.upgrade()
                    {
                        if shutdown {
                            shutdown_host(&host);
                        } else {
                            suspend_host(&host);
                        }
                    }
                }));
            host.borrow_mut().sink = Some(sink);

            deliver_actions(&host, actions);

            let seen = seen.borrow();
            let phases: Vec<_> = seen.iter().map(|event| event.phase).collect();
            // The up was already consumed by the translator, so suspend cannot
            // cancel it again; it must still end GPUI's contact, as a
            // cancellation at the coordinates retained for that contact.
            assert_eq!(
                phases,
                [TouchPhase::Started, TouchPhase::Cancelled],
                "shutdown={shutdown}"
            );
            assert_eq!(seen[1].id, seen[0].id);
            assert_eq!(seen[1].position, point(px(10.), px(10.)));
            assert_eq!(seen.len(), 2, "duplicate terminal delivery");
        }
    }

    #[test]
    fn stale_pointer_release_is_non_activating() {
        for shutdown in [false, true] {
            let host = Rc::new(RefCell::new(RouterHost::new()));
            add_device(&mut host.borrow_mut().router, 1, false, true, false);
            let now = Instant::now();
            let mut actions = host.borrow_mut().router.handle(NativeEvent::PointerButton {
                device: 1,
                button: pointer::BTN_LEFT,
                pressed: true,
                time: now,
            });
            actions.extend(host.borrow_mut().router.handle(NativeEvent::PointerButton {
                device: 1,
                button: pointer::BTN_LEFT,
                pressed: false,
                time: now,
            }));

            let seen = Rc::new(RefCell::new(Vec::new()));
            let seen_sink = seen.clone();
            let weak = Rc::downgrade(&host);
            let sink: Rc<RefCell<dyn InputSink>> =
                Rc::new(RefCell::new(move |input: PlatformInput| {
                    seen_sink.borrow_mut().push(input.clone());
                    if matches!(input, PlatformInput::MouseDown(_))
                        && let Some(host) = weak.upgrade()
                    {
                        if shutdown {
                            shutdown_host(&host);
                        } else {
                            suspend_host(&host);
                        }
                    }
                }));
            host.borrow_mut().sink = Some(sink);

            deliver_actions(&host, actions);

            let seen = seen.borrow();
            assert_eq!(seen.len(), 2, "shutdown={shutdown}");
            assert!(matches!(seen[0], PlatformInput::MouseDown(_)));
            let PlatformInput::MouseUp(up) = &seen[1] else {
                panic!("expected a mouse release")
            };
            assert_eq!(up.button, MouseButton::Left);
            assert_eq!(up.click_count, 0);
            assert_eq!(up.position, point(px(-1.), px(-1.)));
        }
    }

    #[test]
    fn normal_releases_are_unchanged_without_suspension() {
        let host = Rc::new(RefCell::new(RouterHost::new()));
        add_device(&mut host.borrow_mut().router, 1, false, true, true);
        let now = Instant::now();
        let mut actions = host.borrow_mut().router.handle(NativeEvent::Touch {
            device: 1,
            slot: 0,
            kind: TouchKind::Down,
            position: Some(point(px(3.), px(4.))),
        });
        actions.extend(host.borrow_mut().router.handle(NativeEvent::Touch {
            device: 1,
            slot: 0,
            kind: TouchKind::Up,
            position: None,
        }));
        actions.extend(host.borrow_mut().router.handle(NativeEvent::PointerButton {
            device: 1,
            button: pointer::BTN_LEFT,
            pressed: true,
            time: now,
        }));
        actions.extend(host.borrow_mut().router.handle(NativeEvent::PointerButton {
            device: 1,
            button: pointer::BTN_LEFT,
            pressed: false,
            time: now,
        }));

        let seen = Rc::new(RefCell::new(Vec::new()));
        let seen_sink = seen.clone();
        let sink: Rc<RefCell<dyn InputSink>> =
            Rc::new(RefCell::new(move |input: PlatformInput| {
                seen_sink.borrow_mut().push(input);
            }));
        host.borrow_mut().sink = Some(sink);

        deliver_actions(&host, actions);

        let seen = seen.borrow();
        let touch_phases: Vec<_> = seen
            .iter()
            .filter_map(|input| match input {
                PlatformInput::Touch(event) => Some(event.phase),
                _ => None,
            })
            .collect();
        assert_eq!(touch_phases, [TouchPhase::Started, TouchPhase::Ended]);
        let up = seen
            .iter()
            .find_map(|input| match input {
                PlatformInput::MouseUp(event) => Some(event),
                _ => None,
            })
            .expect("normal release");
        assert_eq!(up.click_count, 1);
        assert_eq!(up.position, point(px(0.), px(0.)));
    }

    #[test]
    fn source_gate_defers_changes_made_inside_the_callback() {
        let gate = SourceGate::default();
        // Outside a callback the caller applies the change immediately.
        assert!(gate.request(false));
        gate.enter();
        assert!(!gate.request(false));
        assert!(!gate.request(true));
        // Suspend then resume nets out to keeping the source registered.
        assert_eq!(gate.leave(), Some(true));
        gate.enter();
        assert!(!gate.request(false));
        assert_eq!(gate.leave(), Some(false));
    }

    #[test]
    fn sink_shutdown_on_started_drops_stale_moved_and_delivers_cancelled() {
        let host = Rc::new(RefCell::new(RouterHost::new()));
        add_device(&mut host.borrow_mut().router, 1, false, false, true);
        let mut actions = host.borrow_mut().router.handle(NativeEvent::Touch {
            device: 1,
            slot: 0,
            kind: TouchKind::Down,
            position: Some(point(px(10.), px(10.))),
        });
        actions.extend(host.borrow_mut().router.handle(NativeEvent::Touch {
            device: 1,
            slot: 0,
            kind: TouchKind::Motion,
            position: Some(point(px(20.), px(20.))),
        }));

        let seen = Rc::new(RefCell::new(Vec::new()));
        let seen_sink = seen.clone();
        let weak = Rc::downgrade(&host);
        let sink: Rc<RefCell<dyn InputSink>> =
            Rc::new(RefCell::new(move |input: PlatformInput| {
                let phase = touch_phases(&input);
                seen_sink.borrow_mut().push(phase);
                if phase == Some(TouchPhase::Started)
                    && let Some(host) = weak.upgrade()
                {
                    let actions = {
                        let mut host = host.borrow_mut();
                        if !host.router.is_suspended() {
                            host.delivery.invalidate();
                        }
                        host.router.shutdown()
                    };
                    deliver_actions(&host, actions);
                }
            }));
        host.borrow_mut().sink = Some(sink);

        deliver_actions(&host, actions);

        assert_eq!(
            seen.borrow().as_slice(),
            [Some(TouchPhase::Started), Some(TouchPhase::Cancelled)]
        );
    }

    #[test]
    fn removal_release_in_one_batch_is_cancelled_and_keeps_other_devices() {
        let mut router = router();
        add_device(&mut router, 1, false, true, false);
        add_device(&mut router, 2, false, true, false);
        let now = Instant::now();
        router.handle(NativeEvent::PointerButton {
            device: 1,
            button: pointer::BTN_LEFT,
            pressed: true,
            time: now,
        });
        router.handle(NativeEvent::PointerButton {
            device: 2,
            button: pointer::BTN_RIGHT,
            pressed: true,
            time: now,
        });

        let actions = process_batch(
            &mut router,
            vec![
                NativeEvent::PointerButton {
                    device: 1,
                    button: pointer::BTN_LEFT,
                    pressed: false,
                    time: now,
                },
                NativeEvent::DeviceRemoved { id: 1 },
                NativeEvent::PointerButton {
                    device: 2,
                    button: pointer::BTN_RIGHT,
                    pressed: false,
                    time: now,
                },
            ],
        );
        let releases: Vec<_> = platform(actions)
            .into_iter()
            .filter_map(|input| match input {
                PlatformInput::MouseUp(event) => Some(event),
                _ => None,
            })
            .collect();
        assert_eq!(releases.len(), 2);
        // The removed device's release is cancelled, not a click.
        assert_eq!(releases[0].button, MouseButton::Left);
        assert_eq!(releases[0].click_count, 0);
        assert_eq!(releases[0].position, point(px(-1.), px(-1.)));
        // The unrelated device keeps its normal release.
        assert_eq!(releases[1].button, MouseButton::Right);
        assert_eq!(releases[1].click_count, 1);
        assert_eq!(releases[1].position, point(px(0.), px(0.)));
    }

    struct RepeatHost {
        sink: Option<Rc<RefCell<dyn InputSink>>>,
        repeat: RepeatSource,
        delivery: Delivery,
        stops: Vec<u32>,
    }

    impl ActionHost for RepeatHost {
        fn sink(&self) -> Rc<RefCell<dyn InputSink>> {
            self.sink.clone().expect("test sink")
        }

        fn start_repeat(&mut self, keycode: u32, keystroke: Keystroke) {
            self.repeat.start(keycode, keystroke);
        }

        fn stop_repeat(&mut self, keycode: u32) {
            self.repeat.stop_if(keycode);
        }

        fn stop_repeat_all(&mut self) {
            self.stops.push(0);
            self.repeat.stop();
        }

        fn delivery(&self) -> &Delivery {
            &self.delivery
        }

        fn delivery_mut(&mut self) -> &mut Delivery {
            &mut self.delivery
        }

        fn vt_callback(&self) -> Option<VtSwitchCallback> {
            None
        }
    }

    fn key_batch(router: &mut Router, keycodes: &[(u32, bool)]) -> Vec<InputAction> {
        process_batch(
            router,
            keycodes
                .iter()
                .map(|(keycode, pressed)| NativeEvent::Key {
                    device: 1,
                    keycode: *keycode,
                    pressed: *pressed,
                })
                .collect(),
        )
    }

    #[test]
    fn modifier_order_controls_the_actual_repeat_timer() {
        // A down then shift down: the repeat starts and is then stopped.
        let mut loop_ = calloop::EventLoop::<()>::try_new().unwrap();
        let emitted = Rc::new(std::cell::Cell::new(0));
        let counter = emitted.clone();
        let emit: Rc<RefCell<dyn FnMut(PlatformInput)>> =
            Rc::new(RefCell::new(move |input: PlatformInput| {
                if matches!(input, PlatformInput::KeyDown(_)) {
                    counter.set(counter.get() + 1);
                }
            }));
        let repeat = RepeatSource::new(loop_.handle(), Duration::from_millis(1), 1000, emit);
        let host = Rc::new(RefCell::new(RepeatHost {
            sink: None,
            repeat,
            delivery: Delivery::default(),
            stops: Vec::new(),
        }));
        let sink: Rc<RefCell<dyn InputSink>> = Rc::new(RefCell::new(|_input: PlatformInput| {}));
        host.borrow_mut().sink = Some(sink);

        let mut first_router = router();
        add_device(&mut first_router, 1, true, false, false);
        let actions = key_batch(&mut first_router, &[(30, true), (42, true)]); // A, Shift
        deliver_actions(&host, actions);
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(30) {
            loop_.dispatch(Duration::from_millis(5), &mut ()).unwrap();
        }
        assert_eq!(emitted.get(), 0);
        assert_eq!(host.borrow().stops, [0]);

        // Shift down then a down: the later key still repeats.
        let mut shifted_router = router();
        add_device(&mut shifted_router, 1, true, false, false);
        let actions = key_batch(&mut shifted_router, &[(42, true), (30, true)]); // Shift, A
        deliver_actions(&host, actions);
        let start = Instant::now();
        while emitted.get() == 0 && start.elapsed() < Duration::from_secs(2) {
            loop_.dispatch(Duration::from_millis(10), &mut ()).unwrap();
        }
        assert!(emitted.get() > 0);
    }

    #[test]
    fn repeat_teardown_delivers_outstanding_touch_cancellation() {
        for shutdown in [false, true] {
            let host = Rc::new(RefCell::new(RouterHost::new()));
            add_device(&mut host.borrow_mut().router, 1, true, false, true);

            let seen = Rc::new(RefCell::new(Vec::new()));
            let seen_sink = seen.clone();
            let weak = Rc::downgrade(&host);
            let sink: Rc<RefCell<dyn InputSink>> =
                Rc::new(RefCell::new(move |input: PlatformInput| {
                    let label = match &input {
                        PlatformInput::Touch(event) => format!("touch:{:?}", event.phase),
                        PlatformInput::KeyDown(_) => "key-down".to_owned(),
                        _ => "other".to_owned(),
                    };
                    seen_sink.borrow_mut().push(label);
                    if matches!(input, PlatformInput::KeyDown(_))
                        && let Some(host) = weak.upgrade()
                    {
                        if shutdown {
                            shutdown_host(&host);
                        } else {
                            suspend_host(&host);
                        }
                    }
                }));
            host.borrow_mut().sink = Some(sink);

            let down = host.borrow_mut().router.handle(NativeEvent::Touch {
                device: 1,
                slot: 0,
                kind: TouchKind::Down,
                position: Some(point(px(5.), px(5.))),
            });
            deliver_actions(&host, down);

            // The repeat timer delivers through the same queue as decoded
            // input, so a teardown from inside the sink still lets the
            // outstanding contact cancellation drain afterwards.
            deliver_repeat(
                &host,
                PlatformInput::KeyDown(gpui::KeyDownEvent {
                    keystroke: gpui::Keystroke {
                        modifiers: Modifiers::default(),
                        key: "a".into(),
                        key_char: None,
                    },
                    is_held: true,
                    prefer_character_input: false,
                }),
            );

            assert_eq!(
                seen.borrow().as_slice(),
                ["touch:Started", "key-down", "touch:Cancelled"],
                "shutdown={shutdown}"
            );
        }
    }
}
