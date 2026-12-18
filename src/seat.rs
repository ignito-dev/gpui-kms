//! A session and its devices stay on the libseat dispatch thread. No direct
//! device opens, privilege changes, or fallback when the provider refuses access.
use crate::event_loop::LoopControl;
use anyhow::{Context, Result, anyhow, bail, ensure};
use calloop::{
    Interest, LoopHandle, Mode, PostAction,
    generic::Generic,
    ping::{Ping, make_ping},
};
use libseat::{Seat, SeatEvent};
use std::{
    cell::{Cell, RefCell},
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    path::Path,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Default, Debug, PartialEq)]
enum Activation {
    #[default]
    Waiting,
    Active,
    Lost,
    AckFailed(i32),
}

impl Activation {
    fn update(&mut self, event: SeatEvent, acknowledge: impl FnOnce() -> Result<(), i32>) {
        match event {
            SeatEvent::Enable if *self == Self::Waiting => *self = Self::Active,
            SeatEvent::Enable => {} // A revoked device must never be reused.
            SeatEvent::Disable => {
                let result = acknowledge();
                if !matches!(self, Self::AckFailed(_)) {
                    *self = result.err().map_or(Self::Lost, Self::AckFailed);
                }
            }
        }
    }

    fn check(self) -> Result<bool> {
        match self {
            Self::Active => Ok(true),
            Self::Waiting => Ok(false),
            Self::Lost => bail!("libseat disabled during startup"),
            Self::AckFailed(errno) => bail!(
                "libseat disable acknowledgement failed: {}",
                std::io::Error::from_raw_os_error(errno)
            ),
        }
    }
}

const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_VT: u8 = 63;

fn valid_vt(vt: u8) -> bool {
    (1..=MAX_VT).contains(&vt)
}

fn wait_for_enable(
    state: &Cell<Activation>,
    elapsed: impl Fn() -> Duration,
    mut dispatch: impl FnMut(i32) -> Result<()>,
) -> Result<()> {
    while !state.get().check()? {
        let remaining = ACTIVATION_TIMEOUT.saturating_sub(elapsed());
        ensure!(
            !remaining.is_zero(),
            "activation timed out after {ACTIVATION_TIMEOUT:?}"
        );
        // libseat accepts integer milliseconds. A sub-millisecond remainder
        // must not turn into a busy loop or the special -1 (infinite) wait.
        dispatch(remaining.as_millis().max(1) as i32)?;
    }
    Ok(())
}

// Never run GPUI or libinput inside the C listener. In particular, suspend
// can close devices and must be able to borrow the same seat again.
struct Runtime {
    pending: Vec<SeatEvent>,
    ping: Ping,
    control: Weak<LoopControl>,
}

#[derive(Default)]
struct Listener {
    state: Cell<Activation>,
    runtime: RefCell<Option<Runtime>>,
}

impl Listener {
    fn monitor(
        self: &Rc<Self>,
        handle: &LoopHandle<'static, ()>,
        control: Rc<LoopControl>,
        fd: OwnedFd,
        mut dispatch: impl FnMut() -> Result<()> + 'static,
        transition: impl Fn(SeatEvent) -> Result<()> + 'static,
        acknowledge: impl Fn() -> Result<()> + 'static,
    ) -> Result<()> {
        let (ping, source) = make_ping()?;
        let listener = self.clone();
        let loop_control = control.clone();
        let drain = Rc::new(move || {
            listener.drain(&loop_control, &transition, &acknowledge);
        });
        let notified = drain.clone();
        handle
            .insert_source(source, move |(), _, _| notified())
            .map_err(|e| e.error)?;
        let weak = Rc::downgrade(&control);
        handle
            .insert_source(
                Generic::new(fd, Interest::READ, Mode::Level),
                move |ready, _, _| {
                    if let Err(error) = dispatch() {
                        control.fail(error.context("libseat dispatch"));
                    } else if ready.error {
                        control.fail(anyhow!("libseat connection lost"));
                    }
                    drain();
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| e.error)?;
        self.runtime.replace(Some(Runtime {
            pending: Vec::new(),
            ping,
            control: weak,
        }));
        Ok(())
    }

    fn receive(&self, event: SeatEvent, acknowledge: impl FnOnce() -> Result<(), i32>) {
        if let Some(runtime) = self.runtime.borrow_mut().as_mut() {
            if matches!(event, SeatEvent::Disable) {
                self.state.set(Activation::Waiting);
            }
            runtime.pending.push(event);
            // A synchronous device operation can also deliver notifications.
            runtime.ping.ping();
        } else {
            let mut next = self.state.get();
            next.update(event, acknowledge);
            self.state.set(next);
        }
    }

    fn drain(
        &self,
        control: &LoopControl,
        mut transition: impl FnMut(SeatEvent) -> Result<()>,
        mut acknowledge: impl FnMut() -> Result<()>,
    ) {
        let pending = {
            let mut runtime = self.runtime.borrow_mut();
            let Some(runtime) = runtime.as_mut() else {
                return;
            };
            std::mem::take(&mut runtime.pending)
        };
        for (index, &event) in pending.iter().enumerate() {
            match event {
                SeatEvent::Disable => {
                    if let Err(error) = transition(event) {
                        control.fail(error.context("suspend seat"));
                    }
                    // A failed suspension still needs an acknowledgement.
                    match acknowledge() {
                        Ok(()) => log::info!("stage=seat_disable_acknowledged"),
                        Err(error) => {
                            control.fail(error.context("libseat disable acknowledgement"))
                        }
                    }
                }
                SeatEvent::Enable => {
                    // Never resume briefly between two queued revocations.
                    if control.stopping.get()
                        || index + 1 != pending.len()
                        || self
                            .runtime
                            .borrow()
                            .as_ref()
                            .is_some_and(|r| !r.pending.is_empty())
                    {
                        continue;
                    }
                    self.state.set(Activation::Active);
                    if let Err(error) = transition(event) {
                        self.state.set(Activation::Waiting);
                        control
                            .fail(error.context("seat resume failed, supervised restart required"));
                    }
                }
            }
        }
    }
}

/// Clones share a single libseat connection. Devices keep the session alive.
#[derive(Clone)]
pub struct Session {
    seat: Rc<RefCell<Seat>>,
    listener: Rc<Listener>,
    name: String,
}

impl Session {
    /// Wait at most five seconds for the initial enable event after open.
    /// The provider's synchronous open/close calls need an external watchdog.
    pub fn open() -> Result<Self> {
        // SAFETY: geteuid takes no arguments and has no preconditions.
        ensure!(
            unsafe { libc::geteuid() } != 0,
            "run from an unprivileged local session"
        );
        let listener = Rc::new(Listener::default());
        let callback = listener.clone();
        let mut seat = Seat::open(move |seat, event| {
            callback.receive(event, || seat.disable().map_err(|e| e.0));
        })
        .context("libseat open (check seatd or logind session access)")?;
        let name = seat.name().to_owned();
        let session = Self {
            seat: Rc::new(RefCell::new(seat)),
            listener,
            name,
        };
        let start = Instant::now();
        wait_for_enable(
            &session.listener.state,
            || start.elapsed(),
            |timeout| {
                session.seat.borrow_mut().dispatch(timeout)?;
                Ok(())
            },
        )
        .with_context(|| format!("waiting for libseat {} activation", session.name))?;
        session.check_active()?;
        Ok(session)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn monitor(
        &self,
        handle: &LoopHandle<'static, ()>,
        control: Rc<LoopControl>,
        transition: impl Fn(SeatEvent) -> Result<()> + 'static,
    ) -> Result<()> {
        self.check_active()?;
        let fd = self.seat.borrow_mut().get_fd()?.try_clone_to_owned()?;
        let seat = self.seat.clone();
        let ack = self.seat.clone();
        self.listener.monitor(
            handle,
            control,
            fd,
            move || {
                seat.borrow_mut().dispatch(0)?;
                Ok(())
            },
            transition,
            move || {
                ack.borrow_mut().disable()?;
                Ok(())
            },
        )
    }

    pub(crate) fn is_active(&self) -> bool {
        self.listener.state.get() == Activation::Active
    }

    /// Ask the seat provider to switch to a virtual console. Only an active
    /// seat may issue the request, and the kernel accepts consoles 1..=63.
    pub fn switch_session(&self, vt: u8) -> Result<()> {
        ensure!(valid_vt(vt), "invalid VT {vt}, expected 1..={MAX_VT}");
        ensure!(
            self.is_active(),
            "libseat {} is not active, cannot switch to VT {vt}",
            self.name
        );
        self.seat
            .borrow_mut()
            .switch_session(i32::from(vt))
            .with_context(|| format!("libseat {} switch to VT {vt}", self.name))
    }

    /// During startup, flush changes before handing a device to another stage.
    /// Once monitored, calloop owns dispatch, including during libinput resume.
    pub fn check_active(&self) -> Result<()> {
        if self.listener.runtime.borrow().is_none() {
            self.seat
                .borrow_mut()
                .dispatch(0)
                .context("libseat dispatch")?;
        }
        ensure!(
            self.listener.state.get().check()?,
            "libseat {} is inactive",
            self.name
        );
        Ok(())
    }

    pub fn open_device(&self, path: &Path) -> Result<SeatDevice> {
        // libseat-rs 0.2.4 unwraps both conversions internally.
        ensure!(
            path.is_absolute() && path.to_str().is_some_and(|s| !s.contains('\0')),
            "invalid libseat device path {path:?}"
        );
        self.check_active()?;
        let device = self
            .seat
            .borrow_mut()
            .open_device(&path)
            .with_context(|| format!("libseat {} open {}", self.name, path.display()))?;
        let raw = device.as_fd().as_raw_fd();
        // SAFETY: libseat returns a new caller-owned fd. In libseat-rs 0.2.4
        // Device only stores a RawFd. close_device consumes the device ID,
        // leaving the caller responsible for close(fd) even on an error.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let seat = self.seat.clone();
        let listener = self.listener.clone();
        let path = path.to_owned();
        let device = SeatDevice::new(fd, device, move |device| {
            if let Err(error) = seat.borrow_mut().close_device(device) {
                if let Some(control) = listener
                    .runtime
                    .borrow()
                    .as_ref()
                    .and_then(|r| r.control.upgrade())
                {
                    control.fail(anyhow!("libseat close {}: {error}", path.display()));
                }
                return Err(error).context("libseat close_device");
            }
            log::info!("stage=seat_device_closed device={}", path.display());
            Ok(())
        });
        self.check_active()?;
        Ok(device)
    }
}

/// A device lease. The fd is borrowed only, including by DRM. For libinput,
/// retain the lease alongside any duplicated fd until close_restricted.
pub struct SeatDevice {
    fd: OwnedFd,
    // Drop the connection captured by this closure only after the local fd.
    release: Box<dyn FnMut() -> Result<()>>,
}

impl AsFd for SeatDevice {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl SeatDevice {
    fn new<T: 'static>(
        fd: OwnedFd,
        token: T,
        mut close: impl FnMut(T) -> Result<()> + 'static,
    ) -> Self {
        let mut token = Some(token);
        Self {
            fd,
            release: Box::new(move || token.take().map_or(Ok(()), &mut close)),
        }
    }

    /// As with Drop, also closes the local fd. Propagates provider errors.
    pub fn close(mut self) -> Result<()> {
        (self.release)()
    }
}

impl Drop for SeatDevice {
    fn drop(&mut self) {
        if let Err(error) = (self.release)() {
            log::error!("device release failed: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
    };

    #[test]
    fn activation_wait_uses_one_deadline_across_unrelated_events() {
        let state = Cell::new(Activation::Waiting);
        let elapsed = Cell::new(Duration::ZERO);
        let mut waits = Vec::new();
        let result = wait_for_enable(
            &state,
            || elapsed.get(),
            |ms| {
                waits.push(ms);
                elapsed.set(elapsed.get() + Duration::from_millis(2000));
                Ok(())
            },
        );
        assert_eq!(waits, [5000, 3000, 1000]);
        assert!(result.unwrap_err().to_string().contains("timed out"));

        let mut calls = 0;
        wait_for_enable(
            &state,
            || Duration::ZERO,
            |_| {
                calls += 1;
                state.set(Activation::Active);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(calls, 1);
    }

    #[test]
    fn only_kernel_virtual_consoles_are_accepted() {
        assert!(!valid_vt(0));
        assert!(valid_vt(1));
        assert!(valid_vt(MAX_VT));
        assert!(!valid_vt(MAX_VT + 1));
    }

    #[test]
    fn disabled_startup_cannot_reuse_devices() {
        let mut state = Activation::Waiting;
        assert!(!state.check().unwrap());
        state.update(SeatEvent::Enable, || Ok(()));
        assert!(state.check().unwrap());
        let mut acknowledged = 0;
        state.update(SeatEvent::Disable, || {
            acknowledged += 1;
            Ok(())
        });
        state.update(SeatEvent::Enable, || Ok(()));
        assert_eq!(acknowledged, 1);
        assert!(state.check().is_err());
        state.update(SeatEvent::Disable, || Err(libc::EIO));
        assert_eq!(state, Activation::AckFailed(libc::EIO));
    }

    #[test]
    fn calloop_dispatches_seat_fd_and_synchronous_device_notifications() {
        let mut event_loop = calloop::EventLoop::<()>::try_new().unwrap();
        let control = LoopControl::new(event_loop.get_signal());
        let listener = Rc::new(Listener::default());
        listener.state.set(Activation::Active);
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let source = reader.as_fd().try_clone_to_owned().unwrap();
        let callback = listener.clone();
        let trace = Rc::new(RefCell::new(Vec::new()));
        let events = trace.clone();
        let ack = trace.clone();
        listener
            .monitor(
                &event_loop.handle(),
                control.clone(),
                source,
                move || {
                    reader.read_exact(&mut [0])?;
                    callback.receive(SeatEvent::Disable, || panic!("early ack"));
                    Ok(())
                },
                move |event| {
                    events.borrow_mut().push(match event {
                        SeatEvent::Disable => "suspend",
                        SeatEvent::Enable => "resume",
                    });
                    Ok(())
                },
                move || {
                    ack.borrow_mut().push("ack");
                    Ok(())
                },
            )
            .unwrap();
        writer.write_all(&[1]).unwrap();
        event_loop
            .dispatch(Duration::from_secs(1), &mut ())
            .unwrap();
        assert_eq!(*trace.borrow(), ["suspend", "ack"]);
        listener.receive(SeatEvent::Enable, || panic!());
        event_loop
            .dispatch(Duration::from_secs(1), &mut ())
            .unwrap();
        assert_eq!(*trace.borrow(), ["suspend", "ack", "resume"]);
        drop(writer);
        event_loop
            .dispatch(Duration::from_secs(1), &mut ())
            .unwrap();
        assert!(control.stopping.get());
        assert!(
            control
                .failure
                .take()
                .unwrap()
                .to_string()
                .contains("libseat dispatch")
        );
    }

    fn monitored(control: &Rc<LoopControl>) -> Listener {
        let listener = Listener::default();
        listener.state.set(Activation::Active);
        listener.runtime.replace(Some(Runtime {
            pending: Vec::new(),
            ping: make_ping().unwrap().0,
            control: Rc::downgrade(control),
        }));
        listener
    }

    #[test]
    fn runtime_defers_ack_until_after_suspension_and_skips_stale_enables() {
        let event_loop = calloop::EventLoop::<()>::try_new().unwrap();
        let control = LoopControl::new(event_loop.get_signal());
        let listener = monitored(&control);
        let trace = RefCell::new(Vec::new());
        for event in [
            SeatEvent::Disable,
            SeatEvent::Enable,
            SeatEvent::Disable,
            SeatEvent::Enable,
        ] {
            listener.receive(event, || panic!("early acknowledgement"));
        }
        assert!(!listener.state.get().check().unwrap());
        listener.drain(
            &control,
            |event| {
                // It is safe to close devices or process another notification here.
                assert!(listener.runtime.try_borrow_mut().is_ok());
                trace.borrow_mut().push(match event {
                    SeatEvent::Disable => "suspend",
                    SeatEvent::Enable => "resume",
                });
                Ok(())
            },
            || {
                trace.borrow_mut().push("ack");
                Ok(())
            },
        );
        assert_eq!(
            trace.into_inner(),
            ["suspend", "ack", "suspend", "ack", "resume"]
        );
        assert!(listener.state.get().check().unwrap());
        assert!(!control.stopping.get());
    }

    #[test]
    fn runtime_failures_stop_without_retrying_or_skipping_ack() {
        for failure in ["suspend", "ack", "resume"] {
            let event_loop = calloop::EventLoop::<()>::try_new().unwrap();
            let control = LoopControl::new(event_loop.get_signal());
            let listener = monitored(&control);
            listener.receive(SeatEvent::Disable, || panic!());
            listener.receive(SeatEvent::Enable, || panic!());
            let mut acks = 0;
            let mut resumes = 0;
            listener.drain(
                &control,
                |event| {
                    match event {
                        SeatEvent::Disable => ensure!(failure != "suspend", "injected suspend"),
                        SeatEvent::Enable => {
                            resumes += 1;
                            ensure!(failure != "resume", "injected resume");
                        }
                    }
                    Ok(())
                },
                || {
                    acks += 1;
                    ensure!(failure != "ack", "injected ack");
                    Ok(())
                },
            );
            assert_eq!(acks, 1);
            assert_eq!(resumes, usize::from(failure == "resume"));
            assert!(control.stopping.get());
            let error = control.failure.take().unwrap();
            assert!(format!("{error:#}").contains(&format!("injected {failure}")));
        }
    }

    #[test]
    fn release_precedes_fd_close_once_even_on_failure() {
        for explicit in [true, false] {
            let (fd, mut peer) = UnixStream::pair().unwrap();
            peer.set_nonblocking(true).unwrap();
            let mut observer = peer.try_clone().unwrap();
            let count = Rc::new(Cell::new(0));
            let calls = count.clone();
            let device = SeatDevice::new(fd.into(), (), move |()| {
                calls.set(calls.get() + 1);
                assert_eq!(
                    observer.read(&mut [0]).unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                bail!("injected close failure")
            });
            if explicit {
                assert!(device.close().is_err());
            } else {
                drop(device);
            }
            assert_eq!(count.get(), 1);
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
    }
}
