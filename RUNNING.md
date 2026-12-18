# Run gpui-kms on Linux

## Verify a download

Put the downloaded archive and the published `SHA256SUMS` in the same
directory. Choose **one** archive name. Run each command only after the
previous command succeeds.

```sh
archive=gpui-kms-0.1.0-experimental.1-x86_64-unknown-linux-gnu.tar.gz
# For source, use this assignment instead.
# archive=gpui-kms-0.1.0-experimental.1.tar.gz
awk -v name="$archive" '$2 == name' SHA256SUMS | sha256sum -c -
tar -xzf "$archive"
cd "${archive%.tar.gz}"
```

The source archive also includes a manifest of its files. Run
`sha256sum -c SHA256SUMS` inside the extracted source directory.
The native archive lists executable hashes, glibc requirements and shared
libraries in `BUILD.json`. Use the [quick start](README.md#try-the-counter)
to check the configuration before opening any devices.

## Prepare the console

- Use an idle machine with an active local Linux text virtual terminal (VT).
  Keep a separate maintenance session or hardware console available. Run
  the examples as an ordinary user on the local VT. SSH and terminal
  emulators cannot provide the counter's controlling text console.
- Provide a working logind or seatd session with access to the GPU and
  input devices. The backend needs DRM master. Choose a console where no
  compositor or other display application owns the card.
- Install libinput, libseat, libudev, libxkbcommon, XKB keyboard data,
  system fonts and the Vulkan loader and driver for the GPU. The native
  bundle targets x86-64 Linux with glibc 2.35 or newer. It relies on the
  machine's shared libraries.
- The Vulkan driver must expose `VK_KHR_display`, `VK_EXT_direct_mode_display`,
  `VK_EXT_acquire_drm_display`, `VK_EXT_physical_device_drm` and
  `VK_KHR_swapchain`. A desktop Vulkan application can work even when
  direct display is unavailable.

## Inspect a machine

From a native bundle, run `./bin/gpui-kms-probe --help`. To build the probe
from source, use its separate Cargo manifest.

```sh
cargo build --release --locked --manifest-path probe/Cargo.toml
./probe/target/release/gpui-kms-probe --help
```

Identify connected connectors before setting the output variables.

```sh
for status in /sys/class/drm/card*-*/status; do
    [ -r "$status" ] && printf '%s  %s\n' "$status" "$(cat "$status")"
done
```

For example, if `/sys/class/drm/card1-DP-1/status` reports `connected`,
select the primary node `/dev/dri/card1` and connector `DP-1`. Substitute
the values for your display in both commands.

```sh
export GPUI_KMS_DEVICE=/dev/dri/card1
export GPUI_KMS_CONNECTOR=DP-1
```

Use the probe from the active local console. For a source build, substitute
`./probe/target/release/gpui-kms-probe` for the path below.

```sh
./bin/gpui-kms-probe --device "$GPUI_KMS_DEVICE" --connector "$GPUI_KMS_CONNECTOR"
```

The default probe opens devices and reports the inventory and Vulkan
capabilities. It does not present frames. Use `--help` to interpret blocker
codes. The optional `--acquire` and `--present` modes take control of the
display. A successful submission alone cannot confirm visible pixels.
Inspect any saved report for device identifiers before sharing it.

## Run the counter

Keep both variables set. From the native archive, use the following
commands. For a source build, set `demo=./target/release/examples/standalone`.

```sh
demo=./bin/standalone
"$demo" --check
timeout --signal=TERM --kill-after=5s 30s "$demo"
```

The check validates the arguments and output names without accessing
devices. Rendering requires both names. The counter refuses an incomplete
pair and will not silently choose another output. Automatic mode selection
prefers the current mode, then a preferred mode, then the largest mode
shared by DRM and Vulkan.

Tap inside the counter, then tap **EXIT** and **CONFIRM EXIT**. If the
30-second limit expires first, GNU timeout sends SIGTERM and normally
returns status 124. SIGINT and SIGTERM request an orderly shutdown.
The backend releases the Vulkan display and DRM device and attempts to
restore the saved console modes. A forced kill skips cleanup.

## Explore the other examples

The native bundle places the examples in `bin/`. To build them from source
run `cargo build --release --locked --example hello --example seat_smoke`
and use `target/release/examples/` instead.

- Run `timeout --signal=TERM --kill-after=5s 30s ./bin/hello` with both
  variables still set. Hold the press target, slide out and release to see
  cancellation. Try the tap control, scroll the list and start or stop the
  animation. Use the two-step exit control. Without either variable,
  `hello` scans for an output automatically.
- To check seat access to a known touchscreen, replace `eventN` in
  `timeout 10s ./bin/seat_smoke --open-touch /dev/input/eventN` with the
  actual input node. This opens and closes the device without reading
  events. Run it separately from the graphical examples.

## Troubleshooting and recovery

| Symptom | Action |
| --- | --- |
| The loader reports a missing library | Check the library names in `BUILD.json`. Install matching runtime packages or build from source on the target. |
| The counter rejects the VT | Sign in on the active local text console. Check that the session owns the seat. |
| DRM master is unavailable | Check for another display owner. Use an idle, dedicated console and verify logind or seatd access. |
| The probe finds no matching mode or display | Check the card, connector, kernel driver and Vulkan driver. Review the reported DRM and Vulkan modes. |
| Touch input is absent | Confirm that the device belongs to the same seat and check its node with `seat_smoke` after closing the window. |

If the screen stays blank, use the maintenance session to identify the
process and its controlling VT. For the diagnostics panel, replace
`standalone` with `hello`.

```sh
ps -C standalone -o pid,user,tty,lstart,args
```

Confirm the exact process you launched before sending `kill -TERM PID`
with its numeric PID. Allow at least five seconds for cleanup. If the same
process still exists, recheck its identity before using `kill -KILL PID` as
a last resort. If the console remains unavailable, use the machine's normal
console recovery procedure. Avoid switching VTs or stopping a display
manager to recover the example. After seat or display loss, verify that
the console is usable and the output is connected before restarting.
