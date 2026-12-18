// Adapted from gpui_platform_linux 0.3.0, src/linux/dispatcher.rs
// Copyright 2022 - 2025 Zed Industries, Inc.
// Licensed under Apache-2.0, see LICENSE-APACHE.
// Use the public GPUI queues, coalesce pings and limit foreground work per turn.
use anyhow::Result;
use calloop::{
    LoopHandle,
    ping::{Ping, make_ping},
};
use gpui::{
    PlatformDispatcher, Priority, PriorityQueueReceiver, PriorityQueueSender, RunnableVariant,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

pub(crate) struct Dispatcher {
    main: thread::ThreadId,
    foreground: PriorityQueueSender<RunnableVariant>,
    ping: Ping,
    background: PriorityQueueSender<RunnableVariant>,
    delayed: mpsc::Sender<(Instant, RunnableVariant)>,
}

impl Dispatcher {
    pub fn new(handle: &LoopHandle<'static, ()>) -> Result<Arc<Self>> {
        let (foreground, mut queue) = PriorityQueueReceiver::<RunnableVariant>::new();
        let (ping, source) = make_ping()?;
        let retry = ping.clone();
        let weak = handle.downgrade();
        handle
            .insert_source(source, move |(), _, _| {
                let Some(handle) = weak.upgrade() else { return };
                for _ in 0..64 {
                    let Ok(Some(runnable)) = queue.try_pop() else {
                        break;
                    };
                    handle.insert_idle(move |_| {
                        runnable.run();
                    });
                }
                if !queue.is_empty() {
                    retry.ping();
                }
            })
            .map_err(|e| e.error)?;

        let (background, workers) = PriorityQueueReceiver::<RunnableVariant>::new();
        let count = thread::available_parallelism().map_or(2, |n| n.get().max(2));
        for i in 0..count {
            let worker = workers.clone();
            thread::Builder::new()
                .name(format!("gpui-worker-{i}"))
                .spawn(move || {
                    for runnable in worker.iter() {
                        runnable.run();
                    }
                })?;
        }

        // GPUI timers also have to complete when the main thread is blocking
        // on a background future. Keep them independent of the display loop.
        let (delayed, rx) = mpsc::channel();
        thread::Builder::new()
            .name("gpui-timer".into())
            .spawn(move || timers(rx))?;
        Ok(Arc::new(Self {
            main: thread::current().id(),
            foreground,
            ping,
            background,
            delayed,
        }))
    }
}

fn timers(rx: mpsc::Receiver<(Instant, RunnableVariant)>) {
    let mut queue: BTreeMap<Instant, Vec<RunnableVariant>> = BTreeMap::new();
    loop {
        let next = match queue.first_key_value() {
            None => rx.recv().ok(),
            Some((&time, _)) if time <= Instant::now() => {
                if let Some(tasks) = queue.remove(&time) {
                    for task in tasks {
                        task.run();
                    }
                }
                continue;
            }
            Some((&time, _)) => {
                match rx.recv_timeout(time.saturating_duration_since(Instant::now())) {
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    result => result.ok(),
                }
            }
        };
        let Some((time, task)) = next else { break };
        queue.entry(time).or_default().push(task);
    }
}

impl PlatformDispatcher for Dispatcher {
    fn is_main_thread(&self) -> bool {
        thread::current().id() == self.main
    }
    fn dispatch(&self, task: RunnableVariant, priority: Priority) {
        if self.background.send(priority, task).is_err() {
            log::error!("GPUI worker queue closed");
        }
    }
    fn dispatch_on_main_thread(&self, task: RunnableVariant, priority: Priority) {
        match self.foreground.send(priority, task) {
            Ok(()) => self.ping.ping(),
            // A local runnable can contain !Send state. As in GPUI Linux,
            // never destroy it on a worker after the main loop has exited.
            Err(task) => std::mem::forget(task),
        }
    }
    fn dispatch_after(&self, duration: Duration, task: RunnableVariant) {
        if let Some(deadline) = Instant::now().checked_add(duration) {
            if let Err(e) = self.delayed.send((deadline, task)) {
                std::mem::forget(e);
            }
        } else {
            // A deadline beyond the clock range remains pending.
            std::mem::forget(task);
        }
    }
    fn spawn_realtime(&self, f: Box<dyn FnOnce() + Send>) {
        thread::spawn(move || {
            let param = libc::sched_param { sched_priority: 65 };
            // SAFETY: adjust only this live thread using a valid sched_param.
            let error = unsafe {
                libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param)
            };
            if error != 0 {
                log::warn!(
                    "realtime priority unavailable: {}",
                    std::io::Error::from_raw_os_error(error)
                );
            }
            f();
        });
    }
}
