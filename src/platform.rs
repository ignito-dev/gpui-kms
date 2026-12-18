use crate::{
    DrmOutput, KmsDisplay, KmsOptions, Startup,
    dispatcher::Dispatcher,
    event_loop::{FramePacer, LoopControl},
    input::{InputMapping, Rotation},
    input_bridge::InputBridge,
    recovery::{self, Console, Termination},
    render::{self, RenderTarget},
    watchdog::Watchdog,
    window::{KmsWindow, WindowEvents, WindowGuard},
};
use anyhow::{Context as _, anyhow};
use calloop::EventLoop;
use futures::channel::oneshot;
use gpui::{
    Action, ActivityGuard, AnyWindowHandle, BackgroundExecutor, ClipboardItem, CursorStyle,
    DummyKeyboardMapper, ForegroundExecutor, GestureTuning, Keymap, Menu, MenuItem,
    OperatingSystem, OwnedMenu, PathPromptOptions, Platform, PlatformDisplay, PlatformGestures,
    PlatformInfo, PlatformKeyboardLayout, PlatformKeyboardMapper, PlatformTarget,
    PlatformTextSystem, PlatformWindow, Result, Task, ThermalState, WindowAppearance, WindowParams,
};
use gpui_renderer_wgpu::CosmicTextSystem;
use std::{
    cell::RefCell,
    ffi::OsString,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

struct Layout(String);
impl PlatformKeyboardLayout for Layout {
    fn id(&self) -> &str {
        &self.0
    }
    fn name(&self) -> &str {
        &self.0
    }
}

struct Gestures(GestureTuning);
impl PlatformGestures for Gestures {
    fn tuning(&self) -> GestureTuning {
        self.0
    }
}

type Listener = RefCell<Option<Box<dyn FnMut()>>>;

/// GPUI platform that owns the seat, event loop, input devices and Vulkan display.
pub struct KmsPlatform {
    options: KmsOptions,
    event_loop: RefCell<Option<EventLoop<'static, ()>>>,
    control: Rc<LoopControl>,
    pacer: Option<Rc<FramePacer>>,
    watchdog: RefCell<Option<Watchdog>>,
    restart: RefCell<Option<Command>>,
    background: BackgroundExecutor,
    foreground: ForegroundExecutor,
    text: Arc<CosmicTextSystem>,
    display: Option<Rc<KmsDisplay>>,
    // Declared before presentation: on every error path the libinput context
    // must close before the renderer releases the DRM surface and seat device.
    input: RefCell<Option<InputBridge>>,
    presentation: RefCell<Option<Rc<RenderTarget>>>,
    window: Rc<WindowEvents>,
    /// One live window at a time, independent of who owns the presentation.
    window_guard: WindowGuard,
    clipboard: RefCell<Option<ClipboardItem>>,
    primary: RefCell<Option<ClipboardItem>>,
    menus: RefCell<Vec<OwnedMenu>>,
    dock_menu: RefCell<Vec<MenuItem>>,
    quit: RefCell<Option<Box<dyn FnMut() -> bool>>>,
    displays_changed: Listener,
    layout_changed: Listener,
    sleep: Listener,
    wake: Listener,
    // Also preserve teardown order if the platform never runs.
    console: RefCell<Option<Rc<Console>>>,
    termination: RefCell<Option<Termination>>,
}

impl KmsPlatform {
    /// Complete all fallible startup before handing control to GPUI.
    pub fn new(options: KmsOptions) -> Result<Self> {
        // Block before libseat, dispatcher, font and driver initialization.
        options.validate()?;
        let termination = Termination::block().context("block termination signals")?;
        let watchdog = Watchdog::from_env().context("configure systemd notifications")?;
        let console = Console::capture()?.map(Rc::new);
        let output = DrmOutput::discover(&options)?;
        if let Some(console) = &console {
            console.enter()?;
        } else {
            log::warn!(
                "stage=console_unavailable no controlling Linux VT, leaving console to seat provider"
            );
        }
        let mut platform = Self::initialize(options, output.startup, &termination)?;
        let handle = platform
            .event_loop
            .borrow()
            .as_ref()
            .context("missing KMS event loop")?
            .handle();
        let presentation = Rc::new(render::prepare(
            output,
            &platform.options,
            platform.control.clone(),
        )?);
        let pacer = FramePacer::new(
            presentation
                .display
                .refresh_interval()
                .context("missing refresh interval")?,
            Rc::downgrade(&platform.window),
            platform.control.clone(),
            presentation.output().startup,
        );
        recovery::monitor(
            &handle,
            &presentation,
            platform.window.clone(),
            pacer.clone(),
            console.clone(),
        )
        .context("register libseat session")?;
        let mapping = InputMapping::new(
            presentation.display.timing.width as f32,
            presentation.display.timing.height as f32,
            presentation.display.scale,
            Rotation::None,
        )
        .context("input mapping for the selected mode")?;
        // Keep the presentation owned by the platform before opening input,
        // so an input error still drops libinput before the renderer.
        platform.presentation.replace(Some(presentation.clone()));
        let input = InputBridge::open(
            &presentation.output().session,
            &handle,
            mapping,
            &platform.options,
            &platform.window,
        )
        .context("open libinput on the seat")?;
        platform.input.replace(Some(input));
        platform.console.replace(console);
        platform.termination.replace(Some(termination));
        platform.pacer = Some(pacer);
        platform.watchdog.replace(watchdog);
        platform.display = Some(presentation.display.clone());
        Ok(platform)
    }

    fn initialize(
        options: KmsOptions,
        startup: Startup,
        termination: &Termination,
    ) -> Result<Self> {
        let event_loop = EventLoop::try_new()?;
        let control = LoopControl::new(event_loop.get_signal());
        termination.register(&event_loop.handle(), control.clone())?;
        let dispatcher = Dispatcher::new(&event_loop.handle())?;
        let text = if options.system_fonts {
            CosmicTextSystem::new("IBM Plex Sans")
        } else {
            CosmicTextSystem::new_without_system_fonts("IBM Plex Sans")
        };
        startup.mark("fonts_ready");
        Ok(Self {
            options,
            control,
            pacer: None,
            watchdog: Default::default(),
            event_loop: RefCell::new(Some(event_loop)),
            restart: Default::default(),
            background: BackgroundExecutor::new(dispatcher.clone()),
            foreground: ForegroundExecutor::new(dispatcher),
            text: Arc::new(text),
            display: None,
            input: Default::default(),
            presentation: Default::default(),
            window: Rc::new(WindowEvents::new()),
            window_guard: Default::default(),
            clipboard: Default::default(),
            primary: Default::default(),
            menus: Default::default(),
            dock_menu: Default::default(),
            quit: Default::default(),
            displays_changed: Default::default(),
            layout_changed: Default::default(),
            sleep: Default::default(),
            wake: Default::default(),
            console: Default::default(),
            termination: Default::default(),
        })
    }
}

fn unsupported<T>(service: &str) -> Result<T> {
    Err(anyhow!("{service} unavailable on KMS"))
}

fn no_dialog<T>() -> oneshot::Receiver<Result<Option<T>>> {
    let (tx, rx) = oneshot::channel();
    let _ = tx.send(unsupported("file dialogs"));
    rx
}

impl Platform for KmsPlatform {
    fn platform_info(&self) -> PlatformInfo {
        PlatformInfo {
            os: OperatingSystem::Linux,
            target: PlatformTarget::Native,
        }
    }
    fn background_executor(&self) -> BackgroundExecutor {
        self.background.clone()
    }
    fn foreground_executor(&self) -> ForegroundExecutor {
        self.foreground.clone()
    }
    fn text_system(&self) -> Arc<dyn PlatformTextSystem> {
        self.text.clone()
    }
    fn run(&self, launch: Box<dyn FnOnce()>) {
        let Some(mut event_loop) = self.event_loop.take() else {
            log::error!("KMS platform already started");
            return;
        };
        let handle = event_loop.handle();
        let arm = |wakeups| {
            if let Some(pacer) = &self.pacer {
                pacer.arm(&handle);
                pacer.verify_idle(&handle, wakeups, || {
                    self.presentation
                        .borrow()
                        .as_ref()
                        .is_some_and(|target| target.output().session.is_active())
                });
            }
        };
        launch();
        let mut wakeups = 0;
        arm(wakeups);
        let mut watchdog = self.watchdog.take();
        // A synchronous present in launch still needs a completed dispatch
        // before READY. Ordinary runs keep calloop's unlimited idle sleep.
        let mut timeout = (watchdog.is_some()
            && self.pacer.as_ref().is_some_and(|p| p.progress().ready))
        .then_some(Duration::ZERO);
        while !self.control.stopping.get() {
            if let Err(error) = event_loop.dispatch(timeout, &mut ()) {
                self.control.fail(anyhow!("KMS event loop: {error}"));
                break;
            }
            wakeups += 1;
            arm(wakeups);
            if !self.control.stopping.get()
                && let (Some(notify), Some(pacer)) = (&mut watchdog, &self.pacer)
            {
                match notify.after_dispatch(Instant::now(), pacer.progress()) {
                    Ok(next) => timeout = next,
                    Err(error) => self.control.fail(error),
                }
            }
        }
        self.control.stop();
        if let Some(notify) = watchdog
            && self.restart.borrow().is_none()
        {
            notify.stopping();
        }
        if let Some(pacer) = &self.pacer {
            pacer.summary(wakeups);
        }
        if let Err(error) = recovery::suspend(&self.window) {
            self.control.fail(error);
        }
        self.window.input_session.take();
        // Drop libinput and its seat device leases before GPUI clears the
        // window, and before the presentation releases the DRM surface.
        self.input.take();
        // GPUI's quit hook clears its windows. The platform still owns the
        // presentation until here, so the renderer outlives input and window
        // cleanup even if a window was removed early.
        let shutdown = self.quit.take().is_none_or(|mut quit| quit());
        self.presentation.take(); // launch with no window
        if !shutdown || self.window.handle.get().is_some() {
            self.control
                .fail(anyhow!("GPUI shutdown incomplete, refusing restart"));
        }
        drop(handle);
        drop(event_loop);
        if let Some(console) = self.console.take()
            && let Err(error) = console.restore()
        {
            self.control.fail(error);
        }
        self.termination.take();
        // Platform::run has no error return. Fail after orderly shutdown so
        // a supervisor sees loss/exhaustion as a failed process.
        if let Some(error) = self.control.failure.take() {
            panic!("fatal KMS session error: {error:#}");
        }
        if let Some(mut command) = self.restart.take() {
            log::error!("KMS restart failed: {}", command.exec());
        }
    }
    fn quit(&self) {
        self.control.stop();
    }
    fn restart(&self, path: Option<PathBuf>, args: Vec<OsString>) {
        match path.map_or_else(|| self.app_path(), Ok) {
            Ok(path) => {
                let mut command = Command::new(path);
                command.args(args);
                self.restart.replace(Some(command));
                self.quit();
            }
            Err(error) => log::error!("cannot restart KMS app: {error}"),
        }
    }
    fn on_quit(&self, f: Box<dyn FnMut() -> bool>) {
        self.quit.replace(Some(f));
    }
    fn on_system_sleep(&self, f: Box<dyn FnMut()>) {
        self.sleep.replace(Some(f));
    }
    fn on_system_wake(&self, f: Box<dyn FnMut()>) {
        self.wake.replace(Some(f));
    }
    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        self.primary_display().into_iter().collect()
    }
    fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        self.display.clone().map(|d| d as Rc<dyn PlatformDisplay>)
    }
    fn on_displays_changed(&self, f: Box<dyn FnMut()>) {
        self.displays_changed.replace(Some(f));
    }
    fn active_window(&self) -> Option<AnyWindowHandle> {
        self.window
            .handle
            .get()
            .filter(|_| self.window.active.get())
    }
    fn open_window(
        &self,
        handle: AnyWindowHandle,
        options: WindowParams,
    ) -> Result<Box<dyn PlatformWindow>> {
        log::debug!(
            "KMS fullscreen window requested with bounds {:?}",
            options.bounds
        );
        // Clone rather than take: an early remove_window must not release the
        // renderer while input still holds seat devices. The platform keeps
        // this owner until run() has released input.
        let presentation = self
            .presentation
            .borrow()
            .clone()
            .context("KMS supports one fullscreen window per session")?;
        let pacer = self.pacer.clone().context("missing KMS pacer")?;
        if !self.window_guard.acquire() {
            return Err(anyhow!("KMS supports one fullscreen window per session"));
        }
        Ok(Box::new(KmsWindow::new(
            presentation,
            pacer,
            self.window.clone(),
            self.window_guard.clone(),
            handle,
            self.options.appearance,
        )))
    }
    fn window_appearance(&self) -> WindowAppearance {
        self.options.appearance
    }
    fn text_scale_factor(&self) -> f32 {
        self.options.text_scale_factor
    }
    fn gestures(&self) -> Option<Rc<dyn PlatformGestures>> {
        Some(Rc::new(Gestures(self.options.gestures)))
    }
    fn compositor_name(&self) -> &'static str {
        "kms"
    }
    fn app_path(&self) -> Result<PathBuf> {
        Ok(std::env::current_exe()?)
    }
    fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        let keyboard = &self.options.keyboard;
        let name = if keyboard.variant.is_empty() {
            keyboard.layout.clone()
        } else {
            format!("{}({})", keyboard.layout, keyboard.variant)
        };
        Box::new(Layout(name))
    }
    fn keyboard_mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
        Rc::new(DummyKeyboardMapper)
    }
    fn on_keyboard_layout_change(&self, f: Box<dyn FnMut()>) {
        self.layout_changed.replace(Some(f));
    }
    fn should_auto_hide_scrollbars(&self) -> bool {
        self.options.auto_hide_scrollbars
    }
    fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        self.clipboard.borrow().clone()
    }
    fn write_to_clipboard(&self, item: ClipboardItem) {
        self.clipboard.replace(Some(item));
    }
    fn read_from_primary(&self) -> Option<ClipboardItem> {
        self.primary.borrow().clone()
    }
    fn write_to_primary(&self, item: ClipboardItem) {
        self.primary.replace(Some(item));
    }
    fn set_menus(&self, menus: Vec<Menu>, _: &Keymap) {
        self.menus
            .replace(menus.into_iter().map(|m| m.owned()).collect());
    }
    fn get_menus(&self) -> Option<Vec<OwnedMenu>> {
        Some(self.menus.borrow().clone())
    }
    fn set_dock_menu(&self, items: Vec<MenuItem>, _: &Keymap) {
        self.dock_menu.replace(items);
    }

    // No desktop shell, native menus, file pickers, keyring or power service.
    fn activate(&self, _: bool) {}
    fn hide(&self) {}
    fn hide_other_apps(&self) {}
    fn unhide_other_apps(&self) {}
    fn on_reopen(&self, _: Box<dyn FnMut()>) {}
    fn on_app_menu_action(&self, _: Box<dyn FnMut(&dyn Action)>) {}
    fn on_will_open_app_menu(&self, _: Box<dyn FnMut()>) {}
    fn on_validate_app_menu_command(&self, _: Box<dyn FnMut(&dyn Action) -> bool>) {}
    fn open_url(&self, _: &str) {
        log::debug!("no KMS URL handler");
    }
    fn on_open_urls(&self, _: Box<dyn FnMut(Vec<String>)>) {}
    fn register_url_scheme(&self, _: &str) -> Task<Result<()>> {
        Task::ready(unsupported("URL registration"))
    }
    fn prompt_for_paths(
        &self,
        _: PathPromptOptions,
    ) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
        no_dialog()
    }
    fn prompt_for_new_path(
        &self,
        _: &Path,
        _: Option<&str>,
    ) -> oneshot::Receiver<Result<Option<PathBuf>>> {
        no_dialog()
    }
    fn can_select_mixed_files_and_dirs(&self) -> bool {
        false
    }
    fn reveal_path(&self, _: &Path) {
        log::debug!("no KMS file manager");
    }
    fn open_with_system(&self, _: &Path) {
        log::debug!("no KMS file handler");
    }
    fn thermal_state(&self) -> ThermalState {
        ThermalState::Nominal
    }
    fn on_thermal_state_change(&self, _: Box<dyn FnMut()>) {}
    fn prevent_idle_sleep(&self, _: &str) -> Task<Result<ActivityGuard>> {
        Task::ready(unsupported("sleep inhibitor"))
    }
    fn path_for_auxiliary_executable(&self, _: &str) -> Result<PathBuf> {
        unsupported("auxiliary executables")
    }
    fn write_credentials(&self, _: &str, _: &str, _: &[u8]) -> Task<Result<()>> {
        Task::ready(unsupported("keyring"))
    }
    fn read_credentials(&self, _: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
        Task::ready(unsupported("keyring"))
    }
    fn delete_credentials(&self, _: &str) -> Task<Result<()>> {
        Task::ready(unsupported("keyring"))
    }

    // Pointer events are delivered without drawing a cursor.
    fn set_cursor_style(&self, _: CursorStyle) {}
    fn hide_cursor_until_mouse_moves(&self) {}
    fn is_cursor_visible(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext, Application, Empty};
    use std::{cell::Cell, time::Duration};

    // Exercise GPUI and the real dispatcher without opening devices or
    // claiming to have a display, surface, or renderer.
    fn platform() -> Rc<KmsPlatform> {
        let termination = Termination::block().unwrap();
        let platform = Rc::new(
            KmsPlatform::initialize(
                KmsOptions {
                    system_fonts: false,
                    ..Default::default()
                },
                Startup::start().unwrap(),
                &termination,
            )
            .unwrap(),
        );
        platform.termination.replace(Some(termination));
        platform
    }

    fn with_pacer() -> Rc<KmsPlatform> {
        let mut platform = platform();
        let pacer = FramePacer::new(
            Duration::from_millis(5),
            Rc::downgrade(&platform.window),
            platform.control.clone(),
            Startup::start().unwrap(),
        );
        Rc::get_mut(&mut platform).unwrap().pacer = Some(pacer);
        platform.window.active.set(true);
        let control = platform.control.clone();
        platform
            .event_loop
            .borrow()
            .as_ref()
            .unwrap()
            .handle()
            .insert_source(
                calloop::timer::Timer::from_duration(Duration::from_secs(3)),
                move |_, _, _| {
                    control.fail(anyhow!("test event loop timed out"));
                    calloop::timer::TimeoutAction::Drop
                },
            )
            .unwrap();
        platform
    }

    #[test]
    fn failed_present_then_missing_forced_draws_exit_after_four_attempts_and_cleanup() {
        let platform = with_pacer();
        let pacer = platform.pacer.clone().unwrap();
        let count = Rc::new(Cell::new(0));
        let calls = count.clone();
        let weak = Rc::downgrade(&pacer);
        platform.window.frame.replace(Some(Box::new(move |request| {
            assert!(request.force_render && request.require_presentation);
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                weak.upgrade().unwrap().drawn(Instant::now(), false, false);
            }
        })));
        let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            platform.run(Box::new(move || pacer.request(true)));
        }))
        .unwrap_err();
        assert_eq!(count.get(), 4);
        let diagnostic = failure.downcast_ref::<String>().unwrap();
        assert!(diagnostic.contains("stage=draw_retry_exhausted failures=4"));
        assert!(diagnostic.contains("last_failure=missing_draw action=exit"));
        assert!(platform.window.suspended.get() && platform.termination.borrow().is_none());
    }

    #[test]
    fn lost_notify_socket_ends_session_after_cleanup_with_ready_error() {
        let platform = with_pacer();
        let (watchdog, receiver) = Watchdog::pair(None);
        platform.watchdog.replace(Some(watchdog));
        drop(receiver);
        let pacer = platform.pacer.clone().unwrap();
        // The first synchronous present must still get a dispatch before READY.
        let dispatched = Rc::new(Cell::new(false));
        let observed = dispatched.clone();
        platform
            .event_loop
            .borrow()
            .as_ref()
            .unwrap()
            .handle()
            .insert_idle(move |_| observed.set(true));
        let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            platform.run(Box::new(move || pacer.drawn(Instant::now(), true, false)));
        }))
        .unwrap_err();
        assert!(dispatched.get());
        assert!(
            failure
                .downcast_ref::<String>()
                .unwrap()
                .contains("send READY=1")
        );
        assert!(platform.window.suspended.get() && platform.termination.borrow().is_none());
    }

    #[test]
    fn real_loop_feeds_during_idle_and_stops_feeding_inside_blocked_frame() {
        use calloop::{Interest, Mode, PostAction, generic::Generic};
        let platform = with_pacer();
        let pacer = platform.pacer.clone().unwrap();
        let interval = Duration::from_millis(20);
        let (watchdog, receiver) = Watchdog::pair(Some(interval));
        platform.watchdog.replace(Some(watchdog));
        let calls = Rc::new(Cell::new(0));
        let count = calls.clone();
        let weak = Rc::downgrade(&pacer);
        let probe = receiver.try_clone().unwrap();
        platform.window.frame.replace(Some(Box::new(move |_| {
            let pacer = weak.upgrade().unwrap();
            count.set(count.get() + 1);
            if count.get() == 1 {
                pacer.drawn(Instant::now(), true, false);
                return;
            }
            // A live worker observes the socket while the main thread is stuck.
            let probe = probe.try_clone().unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(interval * 3);
                assert_eq!(
                    probe.recv(&mut [0; 32]).unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
            })
            .join()
            .unwrap();
            pacer.control.stop();
        })));
        let seen = Rc::new(RefCell::new(Vec::new()));
        let messages = seen.clone();
        let request = pacer.clone();
        platform
            .event_loop
            .borrow()
            .as_ref()
            .unwrap()
            .handle()
            .insert_source(
                Generic::new(receiver.try_clone().unwrap(), Interest::READ, Mode::Level),
                move |_, socket, _| {
                    let mut buf = [0; 32];
                    let len = socket.recv(&mut buf)?;
                    messages
                        .borrow_mut()
                        .push(String::from_utf8(buf[..len].to_vec()).unwrap());
                    if &buf[..len] == b"WATCHDOG=1" {
                        request.request(true);
                    }
                    Ok(PostAction::Continue)
                },
            )
            .unwrap();
        platform.run(Box::new(move || pacer.request(true)));
        assert_eq!(*seen.borrow(), ["READY=1", "WATCHDOG=1"]);
        assert_eq!(calls.get(), 2);
        let mut buf = [0; 32];
        let len = receiver.recv(&mut buf).unwrap();
        assert_eq!(&buf[..len], b"STOPPING=1");
    }

    #[test]
    fn termination_signals_cancel_input_then_quit_on_main_and_restore_mask() {
        use nix::sys::signal::{SIGINT, SIGTERM, SigSet, raise};
        let main = std::thread::current().id();
        let original = SigSet::thread_get_mask().unwrap();
        for signal in [SIGINT, SIGTERM] {
            // Preserve an already-blocked signal as well as an unblocked one.
            let mut initial = original;
            initial.add(SIGINT);
            initial.remove(SIGTERM);
            initial.thread_set_mask().unwrap();
            let platform = platform();
            let worker = platform
                .background_executor()
                .spawn(async { SigSet::thread_get_mask().unwrap() });
            let mask = futures::executor::block_on(worker);
            assert!(mask.contains(SIGINT) && mask.contains(SIGTERM));
            let calls = Rc::new(RefCell::new(Vec::new()));
            let observed = calls.clone();
            platform
                .window
                .input_session
                .replace(Some(Box::new(move |event| {
                    assert_eq!(event, recovery::InputTransition::CancelAndSuspend);
                    assert_eq!(main, std::thread::current().id());
                    observed.borrow_mut().push("cancel");
                    Ok(())
                })));
            let observed = calls.clone();
            platform.on_quit(Box::new(move || {
                assert_eq!(main, std::thread::current().id());
                observed.borrow_mut().push("quit");
                // A second termination during teardown is coalesced.
                raise(SIGTERM).unwrap();
                true
            }));
            let control = platform.control.clone();
            platform
                .event_loop
                .borrow()
                .as_ref()
                .unwrap()
                .handle()
                .insert_source(
                    calloop::timer::Timer::from_duration(Duration::from_secs(3)),
                    move |_, _, _| {
                        control.fail(anyhow!("signalfd did not wake calloop"));
                        calloop::timer::TimeoutAction::Drop
                    },
                )
                .unwrap();
            // Thread-directed signals keep unrelated test threads safe.
            platform.run(Box::new(move || raise(signal).unwrap()));
            assert_eq!(*calls.borrow(), ["cancel", "quit"]);
            let restored = SigSet::thread_get_mask().unwrap();
            assert!(restored.contains(SIGINT) && !restored.contains(SIGTERM));
        }
        original.thread_set_mask().unwrap();
    }

    #[test]
    fn input_shutdown_failure_still_calls_quit_and_releases_loop() {
        let platform = platform();
        let stopped = Rc::new(Cell::new(false));
        let observed = stopped.clone();
        platform.on_quit(Box::new(move || {
            observed.set(true);
            true
        }));
        platform.window.input_session.replace(Some(Box::new(|_| {
            Err(anyhow!("injected suspension failure"))
        })));
        let control = platform.control.clone();
        let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            platform.run(Box::new(move || control.stop()));
        }))
        .unwrap_err();
        assert!(
            failure
                .downcast_ref::<String>()
                .unwrap()
                .contains("injected suspension failure")
        );
        assert!(stopped.get() && platform.termination.borrow().is_none());
    }

    #[test]
    fn standalone_application_can_quit_during_launch() {
        let platform = platform();
        let launched = Rc::new(Cell::new(false));
        let called = launched.clone();
        Application::with_platform(platform.clone()).run(move |cx| {
            called.set(true);
            assert!(cx.primary_display().is_none());
            cx.quit();
        });
        assert!(launched.get() && platform.control.stopping.get());
        assert!(platform.quit.borrow().is_none());
    }

    #[test]
    fn fatal_session_failure_runs_shutdown_before_reporting_failure() {
        let platform = platform();
        let shutdown = Rc::new(Cell::new(false));
        let observed = shutdown.clone();
        platform.on_quit(Box::new(move || {
            observed.set(true);
            true
        }));
        let control = platform.control.clone();
        let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            platform.run(Box::new(move || {
                control.fail(anyhow!("injected GPU loss"));
                control.fail(anyhow!("secondary failure"));
            }));
        }))
        .unwrap_err();
        assert!(shutdown.get());
        assert!(platform.event_loop.borrow().is_none());
        assert!(
            failure
                .downcast_ref::<String>()
                .unwrap()
                .contains("injected GPU loss")
        );
    }

    #[test]
    fn gpui_cannot_open_a_window_without_a_presentation() {
        let platform = platform();
        let signal = platform.control.clone();
        let handle = platform.event_loop.borrow().as_ref().unwrap().handle();
        handle
            .insert_source(
                calloop::timer::Timer::from_duration(Duration::from_secs(3)),
                move |_, _, _| {
                    signal.stop();
                    calloop::timer::TimeoutAction::Drop
                },
            )
            .unwrap();
        let rejected = Rc::new(Cell::new(false));
        let result = rejected.clone();
        Application::with_platform(platform).run(move |cx| {
            let open = cx.open_window(Default::default(), |_, cx| cx.new(|_| Empty));
            cx.spawn(async move |cx| {
                result.set(open.await.is_err());
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        assert!(rejected.get());
    }

    #[test]
    fn main_thread_dispatch_and_background_timer() {
        let platform = platform();
        let main = std::thread::current().id();
        let completed = Rc::new(Cell::new(false));
        let done = completed.clone();
        let executor = platform.background_executor();
        let worker = executor.spawn(async move { std::thread::current().id() });
        let timer = executor.timer(Duration::from_millis(1));
        platform
            .foreground_executor()
            .spawn(async move {
                assert_ne!(worker.await, main);
                timer.await;
                assert_eq!(std::thread::current().id(), main);
                done.set(true);
            })
            .detach();
        let mut event_loop = platform.event_loop.take().unwrap();
        let start = std::time::Instant::now();
        while !completed.get() && start.elapsed() < Duration::from_secs(3) {
            event_loop
                .dispatch(Duration::from_millis(50), &mut ())
                .unwrap();
        }
        assert!(completed.get());
    }

    #[test]
    fn active_window_tracks_the_handle_and_session_activity() {
        let platform = platform();
        assert!(platform.active_window().is_none());
        let handle: AnyWindowHandle = gpui::WindowHandle::<Empty>::new(1u64.into()).into();
        platform.window.handle.set(Some(handle));
        assert!(platform.active_window().is_none());
        platform.window.active.set(true);
        assert_eq!(platform.active_window(), Some(handle));
        platform.window.active.set(false);
        assert!(platform.active_window().is_none());
    }

    #[test]
    fn platform_services_are_local_or_explicitly_unsupported() {
        let platform = platform();
        assert_eq!(platform.compositor_name(), "kms");
        assert_eq!(platform.keyboard_layout().name(), "us");
        assert_eq!(
            platform.gestures().unwrap().tuning(),
            GestureTuning::default()
        );
        platform.write_to_primary(ClipboardItem::new_string("primary".into()));
        platform.write_to_clipboard(ClipboardItem::new_string("clipboard".into()));
        assert_eq!(
            platform.read_from_primary().unwrap().text().unwrap(),
            "primary"
        );
        assert_eq!(
            platform.read_from_clipboard().unwrap().text().unwrap(),
            "clipboard"
        );
        let dialog = platform.prompt_for_new_path(Path::new("/"), None);
        assert!(futures::executor::block_on(dialog).unwrap().is_err());
        assert!(futures::executor::block_on(platform.read_credentials("example")).is_err());
    }
}
