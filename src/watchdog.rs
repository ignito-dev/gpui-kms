//! Linux systemd notifications for the standalone, single-panel process.
//! Only the main thread calls after_dispatch, after calloop has run its idles.
use anyhow::{Context, Result, ensure};
use std::{
    env,
    ffi::OsStr,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixDatagram},
        },
    },
    process,
    time::{Duration, Instant},
};

pub(crate) struct Progress {
    pub ready: bool,
    pub outstanding: Option<Instant>,
}

pub(crate) struct Watchdog {
    socket: UnixDatagram,
    interval: Option<Duration>,
    ready: bool,
    next: Option<Instant>,
}

impl Watchdog {
    pub fn from_env() -> Result<Option<Self>> {
        Self::connect(
            env::var_os("NOTIFY_SOCKET").as_deref(),
            env::var_os("WATCHDOG_PID").as_deref(),
            env::var_os("WATCHDOG_USEC").as_deref(),
        )
    }

    fn connect(
        path: Option<&OsStr>,
        pid: Option<&OsStr>,
        usec: Option<&OsStr>,
    ) -> Result<Option<Self>> {
        let Some(path) = path else {
            return Ok(None);
        };
        // A child must not announce readiness or feed its parent's watchdog.
        if let Some(pid) = pid
            && pid.to_str().and_then(|s| s.parse::<u32>().ok()) != Some(process::id())
        {
            return Ok(None);
        }
        let interval = match usec {
            None => None,
            Some(value) => {
                let micros = value
                    .to_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .context("invalid WATCHDOG_USEC")?;
                (micros > 0).then(|| Duration::from_micros(micros) / 2)
            }
        };
        let address = match path.as_bytes() {
            [b'@', name @ ..] if !name.is_empty() => SocketAddr::from_abstract_name(name),
            [b'/', ..] => SocketAddr::from_pathname(path),
            _ => anyhow::bail!("invalid NOTIFY_SOCKET (expected /path or @name)"),
        }
        .context("parse NOTIFY_SOCKET")?;
        let socket = UnixDatagram::unbound().context("create systemd notify socket")?;
        socket.set_nonblocking(true)?;
        socket
            .connect_addr(&address)
            .context("connect NOTIFY_SOCKET")?;
        Ok(Some(Self {
            socket,
            interval,
            ready: false,
            next: None,
        }))
    }

    fn send(&self, message: &str) -> Result<()> {
        let sent = self
            .socket
            .send(message.as_bytes())
            .with_context(|| format!("send {message} to NOTIFY_SOCKET"))?;
        ensure!(sent == message.len(), "incomplete {message} datagram");
        Ok(())
    }

    /// Return calloop's maximum sleep. Unrelated input never postpones a ping.
    /// Before readiness, systemd's startup timeout covers a blocked first draw.
    pub fn after_dispatch(&mut self, now: Instant, progress: Progress) -> Result<Option<Duration>> {
        if !self.ready {
            if !progress.ready {
                return Ok(None);
            }
            self.send("READY=1")?;
            self.ready = true;
            self.next = self.interval.map(|interval| now + interval);
        }
        let Some(interval) = self.interval else {
            return Ok(None);
        };
        if let Some(due) = self.next
            && now < due
        {
            return Ok(Some(due - now));
        }
        if let Some(start) = progress.outstanding
            && now.duration_since(start) >= interval
        {
            // Log once per stall. The next real dispatch can prove recovery
            // immediately. Don't spin on a zero timeout while stuck.
            if self.next.take().is_some() {
                log::warn!(
                    "stage=watchdog_withheld frame_age_ms={}",
                    now.duration_since(start).as_millis()
                );
            }
            return Ok(None);
        }
        self.send("WATCHDOG=1")?;
        self.next = Some(now + interval);
        Ok(Some(interval))
    }

    pub fn stopping(self) {
        if let Err(error) = self.send("STOPPING=1") {
            // An unavailable supervisor must not derail normal signal cleanup.
            log::warn!("stage=notify_stopping error={error:#}");
        }
    }
}

#[cfg(test)]
impl Watchdog {
    pub fn pair(interval: Option<Duration>) -> (Self, UnixDatagram) {
        let (socket, receiver) = UnixDatagram::pair().unwrap();
        receiver.set_nonblocking(true).unwrap();
        (
            Self {
                socket,
                interval,
                ready: false,
                next: None,
            },
            receiver,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    const INTERVAL: Duration = Duration::from_secs(5);

    fn idle() -> Progress {
        Progress {
            ready: true,
            outstanding: None,
        }
    }

    fn receive(receiver: &UnixDatagram) -> String {
        let mut bytes = [0; 32];
        let len = receiver.recv(&mut bytes).unwrap();
        String::from_utf8(bytes[..len].to_vec()).unwrap()
    }

    fn silent(receiver: &UnixDatagram) {
        assert_eq!(
            receiver.recv(&mut [0; 32]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
    }

    #[test]
    fn absent_environment_and_inherited_or_invalid_pid_do_not_connect() {
        let timeout = Some(OsStr::new("10000000"));
        assert!(Watchdog::connect(None, None, timeout).unwrap().is_none());
        for pid in ["0", "invalid", &(process::id() + 1).to_string()] {
            assert!(
                Watchdog::connect(Some(OsStr::new("invalid")), Some(OsStr::new(pid)), timeout)
                    .unwrap()
                    .is_none()
            );
        }
        for path in ["", "@", "relative"] {
            assert!(Watchdog::connect(Some(OsStr::new(path)), None, None).is_err());
        }
        assert!(Watchdog::connect(Some(OsStr::new("/")), None, Some(OsStr::new("-1"))).is_err());
    }

    #[test]
    fn abstract_notify_socket_accepts_own_pid_and_reports_connection_loss() {
        let name = format!("gpui-kms-{}", process::id());
        let address = SocketAddr::from_abstract_name(&name).unwrap();
        let receiver = UnixDatagram::bind_addr(&address).unwrap();
        receiver.set_nonblocking(true).unwrap();
        let path = format!("@{name}");
        let connect = || {
            Watchdog::connect(
                Some(OsStr::new(&path)),
                Some(OsStr::new(&process::id().to_string())),
                Some(OsStr::new("10000000")),
            )
        };
        let mut watchdog = connect().unwrap().unwrap();
        let now = Instant::now();
        assert_eq!(
            watchdog.after_dispatch(now, idle()).unwrap(),
            Some(INTERVAL)
        );
        assert_eq!(receive(&receiver), "READY=1");
        drop(receiver);
        let failure = watchdog.after_dispatch(now + INTERVAL, idle()).unwrap_err();
        assert!(failure.to_string().contains("WATCHDOG=1"));
        watchdog.stopping();
        assert!(connect().is_err());
    }

    #[test]
    fn filesystem_notify_only_has_no_idle_deadline_and_ready_is_sent_once() {
        let path = env::temp_dir().join(format!("gpui-kms-{}.sock", process::id()));
        let receiver = UnixDatagram::bind(&path).unwrap();
        receiver.set_nonblocking(true).unwrap();
        for usec in [None, Some(OsStr::new("0"))] {
            let mut watchdog = Watchdog::connect(Some(path.as_os_str()), None, usec)
                .unwrap()
                .unwrap();
            let now = Instant::now();
            assert_eq!(
                watchdog
                    .after_dispatch(
                        now,
                        Progress {
                            ready: false,
                            outstanding: Some(now)
                        }
                    )
                    .unwrap(),
                None
            );
            silent(&receiver);
            assert_eq!(watchdog.after_dispatch(now, idle()).unwrap(), None);
            assert_eq!(receive(&receiver), "READY=1");
            assert_eq!(
                watchdog.after_dispatch(now + INTERVAL, idle()).unwrap(),
                None
            );
            silent(&receiver);
            watchdog.stopping();
            assert_eq!(receive(&receiver), "STOPPING=1");
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn idle_dispatch_feeds_watchdog_but_stale_frame_withholds_until_recovery() {
        let (mut watchdog, receiver) = Watchdog::pair(Some(INTERVAL));
        let now = Instant::now();
        assert_eq!(
            watchdog.after_dispatch(now, idle()).unwrap(),
            Some(INTERVAL)
        );
        assert_eq!(receive(&receiver), "READY=1");
        assert_eq!(
            watchdog.after_dispatch(now + INTERVAL / 2, idle()).unwrap(),
            Some(INTERVAL / 2)
        );
        silent(&receiver);
        let due = now + INTERVAL;
        assert_eq!(
            watchdog.after_dispatch(due, idle()).unwrap(),
            Some(INTERVAL)
        );
        assert_eq!(receive(&receiver), "WATCHDOG=1");
        for at in [due + INTERVAL, due + INTERVAL * 2] {
            let stalled = Progress {
                ready: true,
                outstanding: Some(due),
            };
            assert_eq!(watchdog.after_dispatch(at, stalled).unwrap(), None);
            silent(&receiver);
        }
        let recovered = due + INTERVAL * 2;
        assert_eq!(
            watchdog.after_dispatch(recovered, idle()).unwrap(),
            Some(INTERVAL)
        );
        assert_eq!(receive(&receiver), "WATCHDOG=1");
        watchdog.stopping();
        assert_eq!(receive(&receiver), "STOPPING=1");
    }
}
