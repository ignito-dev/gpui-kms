# Run gpui-kms on Linux

## Verify a download

Place the source archive and its `.sha256` file in the same directory.
The following commands extract the archive only if its checksum matches,
then verify each file against the included manifest.

```sh
archive=gpui-kms-0.1.0-experimental.tar.gz
sha256sum -c "$archive.sha256" && \
  tar -xzf "$archive" && \
  cd "${archive%.tar.gz}" && \
  sha256sum -c SHA256SUMS
```

[Build the counter](README.md#build-from-source) before continuing.
Run the commands below from the project root using Cargo's default
target directory.

## Prepare the console

- Use an idle machine with an active local Linux text virtual terminal (VT).
  Keep a separate maintenance session or hardware console available. Run
  the examples as an ordinary user on the local VT. SSH and terminal
  emulators cannot provide the counter's controlling text console.
- Provide a working logind or seatd session with access to the GPU and
  input devices. The backend needs DRM master. Choose a console where no
  compositor or other display application owns the card.
- Install libinput, libseat, libudev, libxkbcommon, XKB keyboard data,
  system fonts and the Vulkan loader and driver for the GPU.
- The Vulkan driver must expose `VK_KHR_display`, `VK_EXT_direct_mode_display`,
  `VK_EXT_acquire_drm_display`, `VK_EXT_physical_device_drm` and
  `VK_KHR_swapchain`. A desktop Vulkan application can work even when
  direct display is unavailable.

## Inspect a machine

Build the probe independently of GPUI using its own Cargo manifest.

```sh
cargo build --release --locked --manifest-path probe/Cargo.toml
./probe/target/release/gpui-kms-probe --help
```

Find the connected displays before selecting an output.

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

Run the probe on the active local console.

```sh
./probe/target/release/gpui-kms-probe \
  --device "$GPUI_KMS_DEVICE" --connector "$GPUI_KMS_CONNECTOR"
```

The default probe opens devices and reports the inventory and Vulkan
capabilities. It does not present frames. Use `--help` to interpret blocker
codes. The optional `--acquire` and `--present` modes take control of the
display. A successful submission alone cannot confirm visible pixels.
Inspect any saved report for device identifiers before sharing it.

## Run the counter

Keep both output variables set and start a timed run.

```sh
demo=./target/release/examples/standalone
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

Build both examples from the project root.

```sh
cargo build --release --locked --example hello --example seat_smoke
```

### Touch diagnostics

With both output variables set, run the diagnostics panel.

```sh
timeout --signal=TERM --kill-after=5s 30s ./target/release/examples/hello
```

Hold the press target, slide out and release to see cancellation. Try the
tap control, scroll the list and start or stop the animation. Use the
two-step exit control. If neither variable is set, `hello` scans for an
output automatically.

### Touchscreen access

Close the graphical examples first. Replace `eventN` with your touchscreen's
input node. The seat check opens and closes the device without reading events.

```sh
timeout 10s ./target/release/examples/seat_smoke --open-touch /dev/input/eventN
```

## Troubleshooting and recovery

| Symptom | Action |
| --- | --- |
| The loader reports a missing library | Run `ldd ./target/release/examples/standalone` and install the missing runtime libraries. |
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
