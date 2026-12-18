//! Main-thread ownership of termination signals, the local VT and seat transitions.
use crate::{
    event_loop::{FramePacer, LoopControl},
    render::RenderTarget,
    window::WindowEvents,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use calloop::{Interest, LoopHandle, Mode, PostAction, generic::Generic};
use drm::control::{Device as _, connector};
use gpui::WindowVisibility;
use libseat::SeatEvent;
use linux_raw_sys::ioctl::{KDGETMODE, KDGKBMODE, KDSETMODE, KDSKBMODE, VT_GETSTATE};
use nix::sys::{
    signal::{SIGINT, SIGTERM, SigSet, SigmaskHow, Signal},
    signalfd::{SfdFlags, SignalFd},
};
use std::{
    cell::{Cell, RefCell},
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsFd, AsRawFd},
        unix::fs::OpenOptionsExt,
    },
    rc::Rc,
};

/// Keep the mask beyond the event loop, through renderer and console teardown.
/// Only undo our own changes to the launching thread's mask.
pub(crate) struct Termination {
    fd: Rc<SignalFd>,
    unblock: SigSet,
}

impl Termination {
    pub fn block() -> Result<Self> {
        let mut set = SigSet::empty();
        set.add(SIGINT);
        set.add(SIGTERM);
        let fd = SignalFd::with_flags(&set, SfdFlags::SFD_NONBLOCK | SfdFlags::SFD_CLOEXEC)?;
        let old = set.thread_swap_mask(SigmaskHow::SIG_BLOCK)?;
        for signal in [SIGINT, SIGTERM] {
            if old.contains(signal) {
                set.remove(signal);
            }
        }
        Ok(Self {
            fd: Rc::new(fd),
            unblock: set,
        })
    }

    pub fn register(
        &self,
        handle: &LoopHandle<'static, ()>,
        control: Rc<LoopControl>,
    ) -> Result<()> {
        handle
            .insert_source(
                Generic::new(self.fd.clone(), Interest::READ, Mode::Level),
                move |_, fd, _| {
                    if let Some(signal) = fd.read_signal()? {
                        log::info!("stage=termination signal={}", signal.ssi_signo);
                        if let Ok(name @ (SIGINT | SIGTERM)) =
                            Signal::try_from(signal.ssi_signo as i32)
                        {
                            log::info!("GPUI_KMS_SIGNAL signal={name}");
                        }
                        control.stop();
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| e.error)
            .context("register termination signalfd")?;
        Ok(())
    }
}

impl Drop for Termination {
    fn drop(&mut self) {
        // At most one process and one thread pending instance per standard
        // signal. A stream of new signals must not prevent mask restoration.
        for _ in 0..4 {
            if !matches!(self.fd.read_signal(), Ok(Some(_))) {
                break;
            }
        }
        if let Err(error) = self.unblock.thread_unblock() {
            log::error!("restore termination signal mask: {error}");
        }
    }
}

// linux/kd.h
const KD_TEXT: i32 = 0;
const KD_GRAPHICS: i32 = 1;
const K_OFF: i32 = 4;

/// Pin the controlling VT, never /dev/tty0 (which follows the active VT).
/// Capture before libseat, since the provider may also manage both modes.
pub(crate) struct Console {
    tty: File,
    vt: u32,
    display: i32,
    keyboard: i32,
    restore_pending: Cell<bool>,
}

fn get_mode(tty: &File, request: u32) -> io::Result<i32> {
    let mut value = 0i32;
    // SAFETY: KDGETMODE and KDGKBMODE write a single int.
    if unsafe { libc::ioctl(tty.as_raw_fd(), request as _, &mut value) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}

fn set_mode(tty: &File, request: u32, value: i32) -> io::Result<()> {
    // SAFETY: KDSETMODE and KDSKBMODE take an integer by value.
    if unsafe { libc::ioctl(tty.as_raw_fd(), request as _, value) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Console {
    pub fn capture() -> Result<Option<Self>> {
        let tty = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open("/dev/tty")
        {
            Ok(tty) => tty,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENXIO | libc::ENOENT)) => {
                return Ok(None);
            }
            Err(e) => return Err(e).context("open controlling tty"),
        };
        let mut dev = 0u32;
        // SAFETY: TIOCGDEV writes a Linux encoded device number (unsigned int).
        if unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCGDEV, &mut dev) } < 0 {
            return Err(io::Error::last_os_error()).context("identify controlling tty");
        }
        let vt = libc::minor(dev.into());
        if libc::major(dev.into()) != 4 || !(1..=63).contains(&vt) {
            return Ok(None);
        }
        let console = Self {
            display: get_mode(&tty, KDGETMODE).context("KDGETMODE")?,
            keyboard: get_mode(&tty, KDGKBMODE).context("KDGKBMODE")?,
            tty,
            vt,
            restore_pending: Cell::new(false),
        };
        console.check_active_vt()?;
        ensure!(
            console.display == KD_TEXT,
            "tty{vt} already in graphics mode"
        );
        log::info!("stage=console_saved vt={vt} keyboard={}", console.keyboard);
        Ok(Some(console))
    }

    fn check_session(&self) -> Result<()> {
        // A timeout wrapper may start a new process group inside the same
        // controlling session. Check ownership of the VT itself.
        // SAFETY: query this process and the live terminal held by the guard.
        let (owner, current) = unsafe { (libc::tcgetsid(self.tty.as_raw_fd()), libc::getsid(0)) };
        ensure!(
            owner > 0 && owner == current,
            "tty{} belongs to another session",
            self.vt
        );
        Ok(())
    }

    fn check_active_vt(&self) -> Result<()> {
        self.check_session()?;
        let fd = self.tty.as_raw_fd();
        let mut state = [0u16; 3];
        // SAFETY: linux/vt.h struct vt_stat is three unsigned shorts.
        if unsafe { libc::ioctl(fd, VT_GETSTATE as _, state.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error()).context("VT_GETSTATE");
        }
        ensure!(
            u32::from(state[0]) == self.vt,
            "tty{} is not the active VT",
            self.vt
        );
        Ok(())
    }

    pub fn enter(&self) -> Result<()> {
        self.check_active_vt()?;
        self.restore_pending.set(true);
        if get_mode(&self.tty, KDGKBMODE)? != K_OFF {
            set_mode(&self.tty, KDSKBMODE, K_OFF).context("disable console keyboard")?;
        }
        if get_mode(&self.tty, KDGETMODE)? != KD_GRAPHICS {
            set_mode(&self.tty, KDSETMODE, KD_GRAPHICS).context("enter graphics mode")?;
        }
        Ok(())
    }

    pub fn restore(&self) -> Result<()> {
        if !self.restore_pending.get() {
            return Ok(());
        }
        // The original VT may now be inactive. Restore only its saved state,
        // without switching VTs. Try both operations even after a failure.
        self.check_session()?;
        restore_modes(self.display, self.keyboard, |request, value| {
            set_mode(&self.tty, request, value)
        })?;
        self.restore_pending.set(false);
        log::info!(
            "stage=console_restored vt={} display={} keyboard={}",
            self.vt,
            self.display,
            self.keyboard
        );
        Ok(())
    }
}

fn restore_modes(
    display: i32,
    keyboard: i32,
    mut set: impl FnMut(u32, i32) -> io::Result<()>,
) -> Result<()> {
    let text = set(KDSETMODE, display);
    let keys = set(KDSKBMODE, keyboard);
    match (text, keys) {
        (Ok(()), Ok(())) => Ok(()),
        (text, keys) => bail!("restore console: KDSETMODE={text:?} KDSKBMODE={keys:?}"),
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            log::error!("{error:#}");
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputTransition {
    /// Cancel contacts, release keys/buttons, stop repeat, then suspend libinput.
    CancelAndSuspend,
    /// Discard stale events and resume libinput using fresh device leases.
    Resume,
}

fn input(events: &WindowEvents, transition: InputTransition) -> Result<()> {
    if let Some(callback) = events.input_session.borrow_mut().as_mut() {
        callback(transition)?;
    }
    Ok(())
}

fn notify<T>(slot: &RefCell<Option<impl FnMut(T)>>, value: T) {
    // GPUI can replace this callback synchronously. Leave its replacement installed.
    if let Some(mut callback) = slot.take() {
        callback(value);
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(callback);
        }
    }
}

fn notify_activity(events: &WindowEvents, active: bool) {
    notify(&events.active_changed, active);
    let visibility = if active {
        WindowVisibility::Visible
    } else {
        WindowVisibility::Hidden
    };
    notify(&events.visibility_changed, visibility);
}

pub(crate) fn suspend(events: &WindowEvents) -> Result<()> {
    if events.suspended.replace(true) {
        return Ok(());
    }
    let active = events.active.replace(false);
    let result = input(events, InputTransition::CancelAndSuspend);
    events.modifiers.set(Default::default());
    events.capslock.set(Default::default());
    if events.hovered.replace(false) {
        notify(&events.hover_changed, false);
    }
    if active {
        notify_activity(events, false);
    }
    result.context("cancel and suspend input")
}

fn resume(
    events: &WindowEvents,
    pacer: &FramePacer,
    validate: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if !events.suspended.get() || pacer.control.stopping.get() {
        return Ok(());
    }
    // Seat enable does not renew a revoked device lease. The seat
    // monitor requires a supervised restart if revalidation fails.
    validate()?;
    if let Err(error) = input(events, InputTransition::Resume) {
        // Resume may have opened only a subset of the input devices.
        if let Err(cleanup) = input(events, InputTransition::CancelAndSuspend) {
            log::error!("failed to unwind input resume: {cleanup:#}");
        }
        return Err(error.context("resume input"));
    }
    events.suspended.set(false);
    if events.handle.get().is_some() {
        events.active.set(true);
        notify_activity(events, true);
        pacer.resume();
    }
    Ok(())
}

fn revalidate(target: &RenderTarget) -> Result<()> {
    let output = target.output();
    output.session.check_active()?;
    // Match render::prepare's read-only master check. Never SET_MASTER.
    match drm_ffi::auth::auth_magic_token(output.card.as_fd(), 0) {
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {}
        Err(error) => return Err(error).context("DRM master lost on resume"),
        Ok(_) => bail!("DRM accepted magic zero on resume"),
    }
    let original = &output.connector;
    let current = output.card.get_connector(original.handle(), false)?;
    ensure!(
        current.state() == connector::State::Connected
            && current.modes() == original.modes()
            && current.size() == original.size()
            && current.subpixel() == original.subpixel(),
        "connector or mode inventory changed"
    );
    ensure!(
        !target.renderer().device_lost(),
        "GPU lost during seat suspension"
    );
    Ok(())
}

pub(crate) fn monitor(
    handle: &LoopHandle<'static, ()>,
    target: &Rc<RenderTarget>,
    window: Rc<WindowEvents>,
    pacer: Rc<FramePacer>,
    console: Option<Rc<Console>>,
) -> Result<()> {
    let weak = Rc::downgrade(target);
    target
        .output()
        .session
        .monitor(handle, pacer.control.clone(), move |event| {
            log::info!("stage=seat_event event={event:?}");
            match event {
                SeatEvent::Disable => {
                    pacer.interrupt_idle("seat_disabled");
                    suspend(&window)
                }
                SeatEvent::Enable => resume(&window, &pacer, || {
                    let target = weak
                        .upgrade()
                        .ok_or_else(|| anyhow!("presentation closed"))?;
                    revalidate(&target).with_context(|| {
                        format!(
                            "{} {} {:?}",
                            target.output().path.display(),
                            target.output().connector,
                            target.display.timing
                        )
                    })?;
                    if let Some(console) = &console {
                        console.enter()?;
                    }
                    Ok(())
                }),
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Startup;
    use calloop::EventLoop;
    use gpui::{Empty, Modifiers, WindowHandle};
    use std::time::Duration;

    fn setup() -> (EventLoop<'static, ()>, Rc<WindowEvents>, Rc<FramePacer>) {
        let event_loop = EventLoop::try_new().unwrap();
        let events = Rc::new(WindowEvents::default());
        events
            .handle
            .set(Some(WindowHandle::<Empty>::new(1u64.into()).into()));
        events.active.set(true);
        let pacer = FramePacer::new(
            Duration::from_millis(5),
            Rc::downgrade(&events),
            LoopControl::new(event_loop.get_signal()),
            Startup::start().unwrap(),
        );
        (event_loop, events, pacer)
    }

    #[test]
    fn suspension_gates_armed_frames_and_resume_forces_one_complete_frame() {
        let (mut event_loop, events, pacer) = setup();
        let handle = event_loop.handle();
        let trace = Rc::new(RefCell::new(Vec::new()));
        let log = trace.clone();
        let weak = Rc::downgrade(&events);
        events.input_session.replace(Some(Box::new(move |event| {
            assert!(!weak.upgrade().unwrap().active.get());
            log.borrow_mut().push(match event {
                InputTransition::CancelAndSuspend => "cancel",
                InputTransition::Resume => "resume",
            });
            Ok(())
        })));
        let log = trace.clone();
        events.active_changed.replace(Some(Box::new(move |active| {
            log.borrow_mut()
                .push(if active { "active" } else { "inactive" });
        })));
        let log = trace.clone();
        events
            .visibility_changed
            .replace(Some(Box::new(move |visibility| {
                log.borrow_mut()
                    .push(if visibility == WindowVisibility::Visible {
                        "visible"
                    } else {
                        "hidden"
                    });
            })));
        let log = trace.clone();
        let weak = Rc::downgrade(&pacer);
        events.frame.replace(Some(Box::new(move |options| {
            assert!(options.force_render && options.require_presentation);
            log.borrow_mut().push("frame");
            weak.upgrade()
                .unwrap()
                .drawn(std::time::Instant::now(), true, false);
        })));
        events.modifiers.set(Modifiers {
            shift: true,
            ..Default::default()
        });
        events.hovered.set(true);
        pacer.request(false);
        pacer.arm(&handle);
        suspend(&events).unwrap();
        suspend(&events).unwrap();
        event_loop
            .dispatch(Duration::from_millis(50), &mut ())
            .unwrap();
        assert_eq!(*trace.borrow(), ["cancel", "inactive", "hidden"]);
        assert!(!events.hovered.get() && !events.modifiers.get().shift);
        resume(&events, &pacer, || {
            trace.borrow_mut().push("validate");
            Ok(())
        })
        .unwrap();
        resume(&events, &pacer, || panic!("duplicate enable")).unwrap();
        pacer.arm(&handle);
        event_loop
            .dispatch(Duration::from_millis(50), &mut ())
            .unwrap();
        pacer.arm(&handle);
        event_loop.dispatch(Duration::ZERO, &mut ()).unwrap();
        assert_eq!(
            *trace.borrow(),
            [
                "cancel", "inactive", "hidden", "validate", "resume", "active", "visible", "frame"
            ]
        );
    }

    #[test]
    fn seat_notifications_keep_callbacks_replaced_during_dispatch() {
        let (_event_loop, events, pacer) = setup();
        let trace = Rc::new(RefCell::new(Vec::new()));
        let log = trace.clone();
        let weak = Rc::downgrade(&events);
        events.active_changed.replace(Some(Box::new(move |active| {
            assert!(!active);
            let log = log.clone();
            weak.upgrade()
                .unwrap()
                .active_changed
                .replace(Some(Box::new(move |active| {
                    assert!(active);
                    log.borrow_mut().push("active");
                })));
        })));
        let log = trace.clone();
        let weak = Rc::downgrade(&events);
        events
            .visibility_changed
            .replace(Some(Box::new(move |visibility| {
                assert_eq!(visibility, WindowVisibility::Hidden);
                let log = log.clone();
                weak.upgrade()
                    .unwrap()
                    .visibility_changed
                    .replace(Some(Box::new(move |visibility| {
                        assert_eq!(visibility, WindowVisibility::Visible);
                        log.borrow_mut().push("visible");
                    })));
            })));

        suspend(&events).unwrap();
        resume(&events, &pacer, || Ok(())).unwrap();
        assert_eq!(*trace.borrow(), ["active", "visible"]);
    }

    #[test]
    fn revoked_device_preserves_diagnostic_and_blocks_resume() {
        let (_event_loop, events, pacer) = setup();
        suspend(&events).unwrap();
        events
            .input_session
            .replace(Some(Box::new(|_| panic!("input resumed"))));
        events
            .active_changed
            .replace(Some(Box::new(|_| panic!("activity changed"))));
        events
            .visibility_changed
            .replace(Some(Box::new(|_| panic!("visibility changed"))));

        let error = resume(&events, &pacer, || {
            Err(io::Error::from_raw_os_error(libc::ENODEV)).context("DRM master lost on resume")
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "DRM master lost on resume");
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(libc::ENODEV)
        );
        assert!(events.suspended.get() && !events.active.get());
    }

    #[test]
    fn partial_input_resume_keeps_window_suspended() {
        let (_event_loop, events, pacer) = setup();
        let calls = Rc::new(RefCell::new(Vec::new()));
        let observed = calls.clone();
        events.input_session.replace(Some(Box::new(move |event| {
            observed.borrow_mut().push(event);
            ensure!(
                event != InputTransition::Resume,
                "injected libinput failure"
            );
            Ok(())
        })));
        suspend(&events).unwrap();
        assert!(resume(&events, &pacer, || Ok(())).is_err());
        assert_eq!(
            *calls.borrow(),
            [
                InputTransition::CancelAndSuspend,
                InputTransition::Resume,
                InputTransition::CancelAndSuspend
            ]
        );
        assert!(events.suspended.get() && !events.active.get());
    }

    #[test]
    fn console_restores_both_saved_modes_even_if_either_ioctl_fails() {
        for failure in [None, Some(KDSETMODE), Some(KDSKBMODE)] {
            let mut calls = Vec::new();
            let result = restore_modes(KD_TEXT, 3, |request, value| {
                calls.push((request, value));
                if Some(request) == failure {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                Ok(())
            });
            assert_eq!(calls, [(KDSETMODE, KD_TEXT), (KDSKBMODE, 3)]);
            assert_eq!(result.is_err(), failure.is_some());
        }
    }
}
