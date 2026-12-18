//! Main-thread frame demand. Arm after dispatch (including foreground idles)
//! so requests made inside GPUI's frame callback coalesce with draw retries.
use crate::{Startup, watchdog::Progress, window::WindowEvents};
use anyhow::{Result, anyhow, ensure};
use calloop::{
    LoopHandle, LoopSignal,
    timer::{TimeoutAction, Timer},
};
use gpui::{FrameRequestSource, RequestFrameOptions};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

pub(crate) struct LoopControl {
    signal: LoopSignal,
    pub stopping: Cell<bool>,
    pub failure: RefCell<Option<anyhow::Error>>,
}

impl LoopControl {
    pub fn new(signal: LoopSignal) -> Rc<Self> {
        Rc::new(Self {
            signal,
            stopping: Cell::new(false),
            failure: RefCell::new(None),
        })
    }

    pub fn stop(&self) {
        self.stopping.set(true);
        self.signal.stop();
        self.signal.wakeup();
    }

    pub fn fail(&self, error: anyhow::Error) {
        log::error!("stage=session_failure KMS session failed: {error:#}");
        self.failure.borrow_mut().get_or_insert(error);
        self.stop();
    }
}

const MAX_FAILURES: u32 = 4;
const RETRY_BUDGET: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Frames {
    pending: Option<RequestFrameOptions>,
    armed: bool,
    last_frame: Option<Instant>,
    last_present: Option<Instant>,
    first_failure: Option<Instant>,
    failures: u32,
    last_failure: &'static str,
    ready: bool,
    requests: u64,
    callbacks: u64,
    draws: u64,
    presents: u64,
    intervals: u64,
    interval_sum: Duration,
    max_delay: Duration,
    max_draw: Duration,
}

impl Frames {
    fn request(&mut self, now: Instant, force: bool) {
        self.requests += 1;
        let pending = self.pending.get_or_insert(RequestFrameOptions {
            signal_at: Some(now),
            signal_source: FrameRequestSource::LocalSchedule,
            ..Default::default()
        });
        pending.force_render |= force;
        pending.require_presentation |= force;
    }

    fn deadline(&self, now: Instant, period: Duration) -> Instant {
        self.last_frame.map_or(now, |last| now.max(last + period))
    }

    fn mean_present_interval_ns(&self) -> String {
        self.interval_sum
            .as_nanos()
            .checked_div(u128::from(self.intervals))
            .map_or_else(|| "unavailable".into(), |ns| ns.to_string())
    }

    fn check_budget(&self, now: Instant) -> Result<()> {
        let Some(first) = self.first_failure else {
            return Ok(());
        };
        let elapsed = now.duration_since(first);
        ensure!(
            self.failures < MAX_FAILURES && elapsed < RETRY_BUDGET,
            "stage=draw_retry_exhausted failures={} max_failures={MAX_FAILURES} elapsed_ms={} budget_ms={} last_failure={} action=exit",
            self.failures,
            elapsed.as_millis(),
            RETRY_BUDGET.as_millis(),
            self.last_failure,
        );
        Ok(())
    }

    fn retry(&mut self, start: Instant, end: Instant, reason: &'static str) -> Result<()> {
        self.failures += 1;
        self.first_failure.get_or_insert(start);
        self.last_failure = reason;
        self.check_budget(end)?;
        // Even a slow failed acquisition must yield for at least a period.
        self.last_frame = Some(end);
        self.request(end, true);
        log::warn!(
            "stage=draw_retry failures={} reason={reason}",
            self.failures
        );
        Ok(())
    }

    fn record_draw(
        &mut self,
        start: Instant,
        end: Instant,
        presented: bool,
        redraw: bool,
    ) -> Result<()> {
        self.draws += 1;
        let duration = end.duration_since(start);
        self.max_draw = self.max_draw.max(duration);
        if presented {
            self.presents += 1;
            let interval = self
                .last_present
                .replace(end)
                .map(|last| end.duration_since(last));
            if let Some(interval) = interval {
                self.intervals += 1;
                self.interval_sum += interval;
            }
            log::debug!(
                "present_return={} interval={interval:?} draw_duration={duration:?}",
                self.presents
            );
        }
        if redraw {
            self.retry(start, end, "needs_redraw")
        } else if !presented {
            self.retry(start, end, "not_presented")
        } else {
            self.ready = true;
            self.failures = 0;
            self.first_failure = None;
            Ok(())
        }
    }
}

const SETTLE: Duration = Duration::from_secs(2);
const IDLE_INTERVAL: Duration = Duration::from_secs(60);

struct IdleSample {
    at: Instant,
    cpu: Duration,
    wakeups: u64,
    requests: u64,
    callbacks: u64,
    draws: u64,
    presents: u64,
}

#[derive(Default)]
enum IdleCheck {
    #[default]
    Off,
    Waiting,
    Settling(Instant),
    Measuring(IdleSample),
}

#[derive(Debug, PartialEq)]
enum IdleAction {
    None,
    WakeAt(Instant),
    Report(String),
}

impl IdleCheck {
    // Return a deadline only when entering a new phase. A late dispatch starts
    // a full interval at the actual baseline, never at the scheduled deadline.
    fn advance(
        &mut self,
        now: Instant,
        frames: &Frames,
        wakeups: u64,
        cpu: impl FnOnce() -> std::io::Result<Duration>,
    ) -> Result<IdleAction> {
        match self {
            Self::Waiting if frames.ready => {
                let deadline = now + SETTLE;
                *self = Self::Settling(deadline);
                Ok(IdleAction::WakeAt(deadline))
            }
            Self::Settling(deadline) if now >= *deadline => {
                *self = Self::Measuring(IdleSample {
                    at: now,
                    cpu: cpu()?,
                    wakeups,
                    requests: frames.requests,
                    callbacks: frames.callbacks,
                    draws: frames.draws,
                    presents: frames.presents,
                });
                Ok(IdleAction::WakeAt(now + IDLE_INTERVAL))
            }
            Self::Measuring(start) if now >= start.at + IDLE_INTERVAL => {
                let cpu = cpu()?
                    .checked_sub(start.cpu)
                    .ok_or_else(|| anyhow!("process CPU clock regressed"))?;
                let line = format!(
                    "GPUI_KMS_IDLE_RESULT elapsed_ms={} draws={} presents={} wakeups={} cpu_ms={} frame_requests={} callbacks={}",
                    (now - start.at).as_millis(),
                    frames.draws - start.draws,
                    frames.presents - start.presents,
                    wakeups - start.wakeups,
                    cpu.as_millis(),
                    frames.requests - start.requests,
                    frames.callbacks - start.callbacks,
                );
                *self = Self::Off;
                Ok(IdleAction::Report(line))
            }
            _ => Ok(IdleAction::None),
        }
    }
}

pub(crate) struct FramePacer {
    period: Duration,
    events: Weak<WindowEvents>,
    pub control: Rc<LoopControl>,
    state: RefCell<Frames>,
    idle: RefCell<IdleCheck>,
    startup: Startup,
    cpu_start: Option<Duration>,
}

impl FramePacer {
    pub fn new(
        period: Duration,
        events: Weak<WindowEvents>,
        control: Rc<LoopControl>,
        startup: Startup,
    ) -> Rc<Self> {
        Rc::new(Self {
            period,
            events,
            control,
            state: Default::default(),
            idle: RefCell::new(
                if std::env::var("GPUI_KMS_VERIFY_IDLE").as_deref() == Ok("1") {
                    IdleCheck::Waiting
                } else {
                    IdleCheck::Off
                },
            ),
            startup,
            cpu_start: crate::clock(libc::CLOCK_PROCESS_CPUTIME_ID).ok(),
        })
    }

    pub fn request(&self, force: bool) {
        if !self.control.stopping.get() {
            self.state.borrow_mut().request(Instant::now(), force);
        }
    }

    pub fn progress(&self) -> Progress {
        let state = self.state.borrow();
        // Paused seats have no presentation obligation. Resume discards any
        // stale demand and requests a fresh, complete frame.
        let active = self
            .events
            .upgrade()
            .is_some_and(|events| events.active.get());
        let outstanding = if active {
            state
                .first_failure
                .or_else(|| state.pending.and_then(|request| request.signal_at))
        } else {
            None
        };
        Progress {
            ready: state.ready && active && state.failures == 0,
            outstanding,
        }
    }

    pub fn resume(&self) {
        // Each active VT session gets a fresh retry budget. Exclude the
        // pause from inter-frame statistics as well.
        let mut state = self.state.borrow_mut();
        state.failures = 0;
        state.first_failure = None;
        state.last_frame = None;
        state.last_present = None;
        state.pending = None;
        drop(state);
        self.request(true);
    }

    pub fn arm(self: &Rc<Self>, handle: &LoopHandle<'static, ()>) {
        let mut state = self.state.borrow_mut();
        if self.control.stopping.get()
            || state.armed
            || state.pending.is_none()
            || !self
                .events
                .upgrade()
                .is_some_and(|events| events.active.get())
        {
            return;
        }
        // Include time spent in the rest of this dispatch in the delay.
        let requested = state
            .pending
            .and_then(|request| request.signal_at)
            .unwrap_or_else(Instant::now);
        let mut deadline = state.deadline(requested, self.period);
        if let Some(first) = state.first_failure {
            deadline = deadline.min(first + RETRY_BUDGET);
        }
        let weak = Rc::downgrade(self);
        if let Err(error) =
            handle.insert_source(Timer::from_deadline(deadline), move |due, _, _| {
                if let Some(pacer) = weak.upgrade() {
                    pacer.fire(due);
                }
                TimeoutAction::Drop
            })
        {
            self.control
                .fail(anyhow!("register frame timer: {}", error.error));
            return;
        }
        state.armed = true;
    }

    fn fire(&self, due: Instant) {
        let mut state = self.state.borrow_mut();
        state.armed = false;
        let Some(events) = self.events.upgrade() else {
            return;
        };
        if self.control.stopping.get() || !events.active.get() {
            return;
        }
        let Some(options) = state.pending.take() else {
            return;
        };
        let now = Instant::now();
        if let Err(error) = state.check_budget(now) {
            self.control.fail(error);
            return;
        }
        let delay = now.saturating_duration_since(due);
        state.max_delay = state.max_delay.max(delay);
        state.callbacks += 1;
        let draws_before = state.draws;
        log::debug!(
            "frame_callback={} event_loop_delay={delay:?}",
            state.callbacks
        );
        // GPUI may draw, invalidate or close the window synchronously.
        drop(state);
        if let Some(callback) = events.frame.borrow_mut().as_mut() {
            callback(options);
            // Pace successful frames from callback start and retries from draw end.
            let mut state = self.state.borrow_mut();
            if state.draws != draws_before {
                if state.failures == 0 {
                    state.last_frame = Some(now);
                }
            } else if options.require_presentation
                && events.active.get()
                && !self.control.stopping.get()
                && let Err(error) = state.retry(now, Instant::now(), "missing_draw")
            {
                // A consumed forced request must not strand recovery in idle.
                self.control.fail(error);
            } else if !options.require_presentation
                && state.pending.is_some_and(|next| !next.require_presentation)
            {
                // GPUI deferred an ordinary frame and requested it again.
                // Avoid spinning until its throttle expires. A forced redraw
                // requested in an otherwise idle callback stays immediate.
                state.last_frame = Some(now);
            }
        } else {
            self.control
                .fail(anyhow!("active window lacks GPUI frame callback"));
        }
    }

    pub fn drawn(&self, start: Instant, presented: bool, redraw: bool) {
        let end = Instant::now();
        let mut state = self.state.borrow_mut();
        if presented && !redraw && !state.ready {
            self.startup.mark("first_present_return");
            log::info!("GPUI_KMS_PRESENT_READY");
        }
        if let Err(error) = state.record_draw(start, end, presented, redraw) {
            self.control.fail(error);
        }
    }

    pub fn interrupt_idle(&self, reason: &str) {
        if !matches!(self.idle.take(), IdleCheck::Off) {
            log::error!("GPUI_KMS_IDLE_ERROR reason={reason}");
        }
    }

    pub fn verify_idle(
        &self,
        handle: &LoopHandle<'static, ()>,
        wakeups: u64,
        seat_active: impl FnOnce() -> bool,
    ) {
        if matches!(*self.idle.borrow(), IdleCheck::Off) || self.control.stopping.get() {
            return;
        }
        // A synchronous device operation can queue a disable before the seat
        // monitor has dispatched it.
        if !seat_active() {
            self.interrupt_idle("seat_disabled");
            return;
        }
        // Sample after the entire dispatch, including seat changes, foreground
        // callbacks and the wakeup for the end of the interval. Neither timer
        // participates in GPUI frame demand.
        let next =
            self.idle
                .borrow_mut()
                .advance(Instant::now(), &self.state.borrow(), wakeups, || {
                    crate::clock(libc::CLOCK_PROCESS_CPUTIME_ID)
                });
        match next {
            Ok(IdleAction::WakeAt(at)) => {
                if handle
                    .insert_source(Timer::from_deadline(at), |_, _, _| TimeoutAction::Drop)
                    .is_err()
                {
                    self.interrupt_idle("timer_registration");
                }
            }
            Ok(IdleAction::Report(line)) => log::info!("{line}"),
            Ok(IdleAction::None) => {}
            Err(_) => self.interrupt_idle("cpu_clock"),
        }
    }

    pub fn summary(&self, wakeups: u64) {
        self.interrupt_idle("session_ended");
        let s = self.state.borrow();
        let mean_interval_ns = s.mean_present_interval_ns();
        let cpu_time = self.cpu_start.and_then(|start| {
            crate::clock(libc::CLOCK_PROCESS_CPUTIME_ID)
                .ok()?
                .checked_sub(start)
        });
        log::info!(
            "KMS loop wakeups={wakeups} frame_requests={} callbacks={} draws={} present_returns={} max_event_loop_delay={:?} max_draw={:?} mean_present_interval_ns={mean_interval_ns} process_cpu={cpu_time:?} acquisition=unavailable submit=unavailable visible=unknown",
            s.requests,
            s.callbacks,
            s.draws,
            s.presents,
            s.max_delay,
            s.max_draw
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use calloop::EventLoop;

    const PERIOD: Duration = Duration::from_millis(5);

    #[test]
    fn static_idle_excludes_startup_work_and_counts_the_final_wakeup() {
        let now = Instant::now();
        let mut frames = Frames::default();
        frames.request(now, true);
        frames.pending.take();
        frames.record_draw(now, now, true, false).unwrap();
        let mut check = IdleCheck::Settling(now);
        let cpu = || Ok(Duration::from_millis(900));
        check.advance(now, &frames, 8, cpu).unwrap();
        assert_eq!(
            check.advance(now + IDLE_INTERVAL, &frames, 9, cpu).unwrap(),
            IdleAction::Report("GPUI_KMS_IDLE_RESULT elapsed_ms=60000 draws=0 presents=0 wakeups=1 cpu_ms=0 frame_requests=0 callbacks=0".into())
        );
    }

    #[test]
    fn idle_check_measures_one_full_interval_after_present_and_settling() {
        let mut check = IdleCheck::Waiting;
        let mut frames = Frames::default();
        let at = Instant::now();
        let no_sample = || panic!("unexpected CPU sample");
        frames.record_draw(at, at, false, false).unwrap();
        assert_eq!(
            check.advance(at, &frames, 1, no_sample).unwrap(),
            IdleAction::None
        );
        frames.record_draw(at, at, true, false).unwrap();
        let settle = at + Duration::from_secs(2);
        assert_eq!(
            check.advance(at, &frames, 2, no_sample).unwrap(),
            IdleAction::WakeAt(settle)
        );
        assert_eq!(
            check
                .advance(settle - PERIOD, &frames, 3, no_sample)
                .unwrap(),
            IdleAction::None
        );

        let baseline = settle + PERIOD * 3;
        frames.record_draw(settle, baseline, true, false).unwrap();
        frames.callbacks = 3;
        let end = baseline + Duration::from_secs(60);
        assert_eq!(
            check
                .advance(baseline, &frames, 4, || Ok(Duration::from_secs(3)))
                .unwrap(),
            IdleAction::WakeAt(end)
        );
        assert_eq!(
            check.advance(end - PERIOD, &frames, 5, no_sample).unwrap(),
            IdleAction::None
        );
        frames.request(end, false);
        frames.callbacks += 1;
        frames.record_draw(end, end, false, false).unwrap();
        frames.record_draw(end, end, true, false).unwrap();
        assert_eq!(
            check.advance(end + PERIOD, &frames, 11, || Ok(Duration::from_millis(3023))).unwrap(),
            IdleAction::Report("GPUI_KMS_IDLE_RESULT elapsed_ms=60005 draws=2 presents=1 wakeups=7 cpu_ms=23 frame_requests=2 callbacks=1".into())
        );
        assert_eq!(
            check
                .advance(end + IDLE_INTERVAL, &frames, 12, no_sample)
                .unwrap(),
            IdleAction::None
        );
    }

    #[test]
    fn idle_check_never_requests_frames_or_reports_across_a_seat_interruption() {
        let event_loop = EventLoop::<()>::try_new().unwrap();
        let handle = event_loop.handle();
        let pacer = FramePacer::new(
            PERIOD,
            Weak::new(),
            LoopControl::new(event_loop.get_signal()),
            Startup::start().unwrap(),
        );
        pacer.idle.replace(IdleCheck::Off);
        pacer.drawn(Instant::now(), true, false);
        pacer.verify_idle(&handle, 1, || panic!("disabled check queried seat"));
        pacer.idle.replace(IdleCheck::Waiting);
        pacer.verify_idle(&handle, 2, || true);
        assert!(matches!(*pacer.idle.borrow(), IdleCheck::Settling(_)));
        pacer.idle.replace(IdleCheck::Settling(Instant::now()));
        pacer.verify_idle(&handle, 3, || true);
        assert!(matches!(*pacer.idle.borrow(), IdleCheck::Measuring(_)));
        pacer.verify_idle(&handle, 4, || false);
        pacer.verify_idle(&handle, 5, || true);
        assert!(matches!(*pacer.idle.borrow(), IdleCheck::Off));
        let frames = pacer.state.borrow();
        assert_eq!(frames.requests, 0);
        assert!(!frames.armed && frames.pending.is_none());
        assert!(!pacer.control.stopping.get());
    }

    #[test]
    fn coalesced_demand_preserves_first_signal_and_forced_redraw() {
        let mut state = Frames::default();
        let now = Instant::now();
        state.request(now, false);
        state.request(now + PERIOD, true);
        state.request(now + PERIOD, false);
        let request = state.pending.unwrap();
        assert_eq!(request.signal_at, Some(now));
        assert!(request.force_render && request.require_presentation);
        assert_eq!(state.deadline(now, PERIOD), now);
        state.last_frame = Some(now);
        assert_eq!(state.deadline(now, PERIOD), now + PERIOD);
        let idle = now + PERIOD * 10;
        assert_eq!(state.deadline(idle, PERIOD), idle);
    }

    #[test]
    fn callback_paces_deferred_demand_and_preserves_forced_and_retry_deadlines() {
        let event_loop = EventLoop::<()>::try_new().unwrap();
        let events = Rc::new(WindowEvents::default());
        events.active.set(true);
        let pacer = FramePacer::new(
            PERIOD,
            Rc::downgrade(&events),
            LoopControl::new(event_loop.get_signal()),
            Startup::start().unwrap(),
        );
        let weak = Rc::downgrade(&pacer);
        events.frame.replace(Some(Box::new(move |_| {
            weak.upgrade().unwrap().request(false);
        })));
        pacer.request(false);
        pacer.fire(Instant::now());
        {
            let state = pacer.state.borrow();
            let next = state.pending.unwrap().signal_at.unwrap();
            assert!(state.deadline(next, PERIOD) >= state.last_frame.unwrap() + PERIOD);
            assert_eq!((state.draws, state.failures), (0, 0));
        }
        pacer.state.borrow_mut().last_frame = None;
        let weak = Rc::downgrade(&pacer);
        events.frame.replace(Some(Box::new(move |_| {
            weak.upgrade().unwrap().request(true);
        })));
        pacer.request(false);
        pacer.fire(Instant::now());
        let state = pacer.state.borrow();
        let next = state.pending.unwrap().signal_at.unwrap();
        assert_eq!(state.deadline(next, PERIOD), next);
        drop(state);

        let weak = Rc::downgrade(&pacer);
        events.frame.replace(Some(Box::new(move |_| {
            weak.upgrade().unwrap().drawn(Instant::now(), true, false);
        })));
        pacer.fire(next);
        let state = pacer.state.borrow();
        let frame = state.last_frame.unwrap();
        assert!(frame >= next && frame <= state.last_present.unwrap());
        assert_eq!(state.deadline(frame, PERIOD), frame + PERIOD);
        drop(state);

        let weak = Rc::downgrade(&pacer);
        events.frame.replace(Some(Box::new(move |_| {
            weak.upgrade().unwrap().drawn(Instant::now(), false, false);
        })));
        pacer.request(false);
        pacer.fire(Instant::now());
        let state = pacer.state.borrow();
        let retry = state.pending.unwrap().signal_at.unwrap();
        assert_eq!(state.deadline(retry, PERIOD), retry + PERIOD);
    }

    #[test]
    fn mean_interval_requires_two_present_returns_and_uses_decimal_nanoseconds() {
        let mut state = Frames::default();
        let now = Instant::now();
        state.record_draw(now, now, true, false).unwrap();
        assert_eq!(state.mean_present_interval_ns(), "unavailable");
        state.record_draw(now, now + PERIOD, true, false).unwrap();
        state
            .record_draw(now, now + PERIOD * 3, true, false)
            .unwrap();
        assert_eq!(state.mean_present_interval_ns(), "7500000");
    }

    #[test]
    fn real_calloop_rearms_from_callback_then_sleeps_until_demand() {
        let mut event_loop = EventLoop::try_new().unwrap();
        let handle = event_loop.handle();
        let events = Rc::new(WindowEvents::default());
        events.active.set(true);
        let pacer = FramePacer::new(
            PERIOD,
            Rc::downgrade(&events),
            LoopControl::new(event_loop.get_signal()),
            Startup::start().unwrap(),
        );
        let weak = Rc::downgrade(&pacer);
        let times = Rc::new(RefCell::new(Vec::new()));
        let calls = times.clone();
        events.frame.replace(Some(Box::new(move |request| {
            calls.borrow_mut().push(Instant::now());
            if calls.borrow().len() == 1 {
                assert!(!request.force_render);
                weak.upgrade().unwrap().request(true);
            } else {
                assert!(request.force_render);
                weak.upgrade().unwrap().drawn(Instant::now(), true, false);
            }
        })));
        for _ in 0..5 {
            pacer.request(false);
            pacer.arm(&handle);
        }
        let start = Instant::now();
        while times.borrow().len() < 2 && start.elapsed() < Duration::from_secs(1) {
            event_loop.dispatch(PERIOD * 4, &mut ()).unwrap();
            pacer.arm(&handle);
        }
        let state = pacer.state.borrow();
        assert_eq!(state.callbacks, 2);
        assert!(!state.armed && state.pending.is_none());
        drop(state);
        event_loop.dispatch(PERIOD * 2, &mut ()).unwrap();
        assert_eq!(times.borrow().len(), 2);
        // A timer already in flight must respect both pause and shutdown.
        pacer.request(true);
        pacer.arm(&handle);
        events.active.set(false);
        event_loop.dispatch(PERIOD * 2, &mut ()).unwrap();
        assert!(pacer.state.borrow().pending.is_some());
        events.active.set(true);
        pacer.arm(&handle);
        pacer.control.stop();
        event_loop.dispatch(PERIOD * 2, &mut ()).unwrap();
        assert_eq!(times.borrow().len(), 2);
    }

    #[test]
    fn transient_failures_force_a_delayed_draw_and_reset_on_success() {
        let mut state = Frames::default();
        let now = Instant::now();
        let end = now + PERIOD * 3;
        state.record_draw(now, end, false, false).unwrap();
        assert_eq!(state.presents, 0);
        assert!(state.pending.take().unwrap().force_render);
        assert_eq!(state.deadline(end, PERIOD), end + PERIOD);
        state.record_draw(end, end, true, true).unwrap();
        assert!(state.pending.take().unwrap().require_presentation);
        assert_eq!(state.failures, 2);
        state.record_draw(end, end, true, false).unwrap();
        assert_eq!(state.failures, 0);
        assert!(state.pending.is_none());
        assert!(state.check_budget(end + RETRY_BUDGET).is_ok());
    }

    #[test]
    fn resume_starts_a_fresh_bounded_retry_budget() {
        let event_loop = EventLoop::<()>::try_new().unwrap();
        let pacer = FramePacer::new(
            PERIOD,
            Weak::new(),
            LoopControl::new(event_loop.get_signal()),
            Startup::start().unwrap(),
        );
        let start = Instant::now();
        {
            let mut state = pacer.state.borrow_mut();
            state.record_draw(start, start, true, false).unwrap();
            for i in 1..=3 {
                let at = start + PERIOD * i;
                state.record_draw(at, at, false, false).unwrap();
            }
            state.pending.as_mut().unwrap().signal_at = None;
        }

        pacer.resume();
        let mut state = pacer.state.borrow_mut();
        assert_eq!(state.failures, 0);
        assert!(state.first_failure.is_none());
        assert!(state.last_frame.is_none() && state.last_present.is_none());
        let request = state.pending.take().unwrap();
        assert!(request.signal_at.is_some());
        assert!(request.force_render && request.require_presentation);

        let resumed = start + Duration::from_secs(2);
        for i in 0..3 {
            let at = resumed + PERIOD * i;
            state.record_draw(at, at, false, false).unwrap();
            state.pending.take();
        }
        let deadline = resumed + Duration::from_secs(1);
        assert!(state.check_budget(deadline - PERIOD).is_ok());
        assert!(state.check_budget(deadline).is_err());
        let fourth = resumed + PERIOD * 3;
        assert!(state.record_draw(fourth, fourth, false, false).is_err());
        assert!(state.pending.is_none());
    }

    #[test]
    fn outstanding_age_survives_coalescing_and_failed_draws_but_not_suspension() {
        let event_loop = EventLoop::<()>::try_new().unwrap();
        let events = Rc::new(WindowEvents::default());
        events.active.set(true);
        let pacer = FramePacer::new(
            PERIOD,
            Rc::downgrade(&events),
            LoopControl::new(event_loop.get_signal()),
            Startup::start().unwrap(),
        );
        let now = Instant::now();
        pacer.request(true);
        let first = pacer.progress().outstanding.unwrap();
        pacer.request(false);
        assert_eq!(pacer.progress().outstanding, Some(first));
        pacer.state.borrow_mut().pending.take();
        pacer.drawn(now, true, true);
        assert!(!pacer.progress().ready);
        pacer.drawn(Instant::now(), false, false);
        assert_eq!(pacer.progress().outstanding, Some(now));
        events.active.set(false);
        assert!(pacer.progress().outstanding.is_none());
        events.active.set(true);
        pacer.resume();
        assert!(pacer.progress().outstanding.unwrap() >= first);
        pacer.state.borrow_mut().pending.take();
        pacer.drawn(Instant::now(), true, false);
        assert!(pacer.progress().ready);
        assert!(pacer.progress().outstanding.is_none());
    }

    #[test]
    fn overdue_retry_stops_before_another_callback_and_reports_elapsed_budget() {
        let event_loop = EventLoop::<()>::try_new().unwrap();
        let events = Rc::new(WindowEvents::default());
        events.active.set(true);
        events
            .frame
            .replace(Some(Box::new(|_| panic!("expired retry"))));
        let pacer = FramePacer::new(
            PERIOD,
            Rc::downgrade(&events),
            LoopControl::new(event_loop.get_signal()),
            Startup::start().unwrap(),
        );
        let past = Instant::now() - RETRY_BUDGET;
        pacer
            .state
            .borrow_mut()
            .record_draw(past, past, false, false)
            .unwrap();
        pacer.fire(past);
        assert!(pacer.control.stopping.get());
        let error = pacer.control.failure.take().unwrap().to_string();
        assert!(error.contains("failures=1 max_failures=4"));
        assert!(error.contains("budget_ms=1000 last_failure=not_presented"));
    }

    #[test]
    fn retries_are_limited_by_both_time_and_attempts() {
        let mut state = Frames::default();
        let now = Instant::now();
        for _ in 1..MAX_FAILURES {
            state.record_draw(now, now, false, false).unwrap();
            state.pending.take();
        }
        assert!(state.record_draw(now, now, false, false).is_err());
        assert!(state.pending.is_none());
        let mut state = Frames::default();
        state.record_draw(now, now, false, false).unwrap();
        assert!(state.check_budget(now + RETRY_BUDGET).is_err());
        assert!(
            Frames::default()
                .record_draw(now, now + RETRY_BUDGET, false, false)
                .is_err()
        );
    }
}
