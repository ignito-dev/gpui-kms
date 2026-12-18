# Supervise the diagnostics panel with systemd

Use [gpui-kms-hello.service](gpui-kms-hello.service) as a manual example
for one Linux panel on a reserved, active local VT. The unit has no
install target. Treat service startup and crash recovery as experimental.
Keep a maintenance console available while you adapt it to your system.

## Before deployment

- Reserve tty1 in the image and make it the active text VT before launch.
  Keep getty, login sessions, a compositor and other DRM clients off it.
  The system manager assigns the controlling terminal with `StandardInput=tty`.
  The unit neither switches VTs nor forcibly takes one from another session.
  Keep a separate working maintenance console available.
- Supply a working VT-bound seatd system service and a dedicated unprivileged
  account named `gpui-kms`. Adjust `SupplementaryGroups=seat` to the group
  authorized for the seatd socket on this image. The account must be allowed
  to control its assigned VT and use the target Vulkan driver. Check device,
  input and seat access locally. Avoid broad device permissions.
- Build the panel with `cargo build --release --locked --example hello` from
  the project root. Install `target/release/examples/hello` as
  `/usr/local/bin/gpui-kms-hello`. Provide its runtime libraries, Vulkan ICD,
  fonts and XKB data. Set both output variables to the intended primary DRM
  node and connected kernel connector. The example values are board-specific.
  The service runs the executable directly so systemd monitors its main PID.
- Review the unit in the target image and run
  `systemd-analyze verify ./gpui-kms-hello.service`. An administrator can
  place the reviewed file in `/etc/systemd/system/`, run
  `systemctl daemon-reload` and start it manually with
  `systemctl start gpui-kms-hello.service` once the local VT is ready.
  No automatic boot ordering or installation is provided.

## Health and limits

Without `NOTIFY_SOCKET` the backend creates no notification socket or
watchdog wakeup. A mismatched or malformed `WATCHDOG_PID` suppresses
notifications. A socket alone enables readiness and stopping, with no
heartbeat deadline. A missing or zero `WATCHDOG_USEC` disables heartbeats.
Malformed timeouts and unreachable configured sockets cause startup errors.
READY or heartbeat send failures end the session through normal cleanup.
STOPPING is best effort.

The 30-second startup timeout covers initialization and a blocked first frame.
The main loop sends `READY=1` after a complete present returns and calloop
finishes dispatch. This does not measure visibility or verify touch response.
With the sample's 10-second watchdog the loop sends `WATCHDOG=1` every five
seconds even during idle, without requesting draws. Active frame demand at
least five seconds old suppresses the ping until progress resumes. A blocked
main thread cannot ping. Suspension pauses frame obligations until resume.

Failed draws, renderer redraw requests and forced callbacks that omit drawing
share a budget of four consecutive failures or one second, whichever comes
first. Each retry requests a full redraw after at least one refresh period.
A successful complete present or seat resume resets the budget. A blocked
driver call cannot be interrupted by the retry budget. GPU loss or exhaustion
causes a failed exit after cleanup. The unit waits five seconds between
restarts and allows three starts in 180 seconds. A normal panel exit,
SIGINT or SIGTERM follows orderly teardown without an automatic restart.

## Monitor and recover the panel

Read the journal and check the restart count and last watchdog timestamp.

```sh
journalctl -u gpui-kms-hello.service -b
systemctl show gpui-kms-hello.service -p Result -p NRestarts -p WatchdogTimestampMonotonic
```

If the console stalls or the service repeatedly fails, stop the unit from
the maintenance session with `systemctl stop gpui-kms-hello.service`.
Look for `stage=session_failure`, `stage=draw_retry_exhausted` or
`stage=watchdog_withheld` in the journal.

A crash can bypass display and keyboard cleanup. Verify that the old
process has exited and released its devices. Restore the console using
the recovery procedure for your image. Check the active text VT, keyboard,
seatd access and output selection before starting again. If systemd reports
`start-limit-hit`, clear the limit with
`systemctl reset-failed gpui-kms-hello.service` after resolving the cause.
