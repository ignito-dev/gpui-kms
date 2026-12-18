# gpui-kms

Run one [GPUI](https://gpui.rs/) window fullscreen on Linux without a
desktop, Wayland or X11. gpui-kms uses Vulkan and DRM/KMS for display
and libinput for touch, keyboard and pointer events.

**0.1.0-experimental** · For evaluation on a dedicated machine with a
recovery console. The API may change.

<img src="assets/standalone.png" width="600" alt="The GPUI touch counter and its two-step Exit button, rendered offscreen">

## Build from source

Use Rust 1.100.1 on Linux. Start from a Git checkout or
[verify and extract the source archive](RUNNING.md#verify-a-download).

Install a C linker, pkg-config and the development packages for libinput,
libseat, libudev and libxkbcommon. On Debian or Ubuntu, run

```sh
sudo apt install build-essential pkg-config libinput-dev libseat-dev \
  libudev-dev libxkbcommon-dev
```

From the project root, build the touch counter and check the configuration
without opening the display or input devices.

```sh
cargo build --release --locked --example standalone
./target/release/examples/standalone --check
```

## Run on a display

The demo takes over the screen. From an active local text console,
[select the display and start a 30-second run](RUNNING.md#prepare-the-console).
Tap the counter to increment it. Tap **EXIT**, then **CONFIRM EXIT** to quit.

## Build your own app

Add the experimental release to your project’s `Cargo.toml`.

```toml
[dependencies]
gpui-kms = "=0.1.0-experimental"
```

For a local checkout, use `gpui-kms = { path = "../gpui-kms" }` instead
and adjust the path to your source directory.

1. Copy [the counter example](examples/standalone.rs) to a new project's `src/main.rs`.
2. Run `cargo run -- --check` in your project.
3. Replace the counter with your own view using `gpui_kms::gpui`. Keep
   application setup on the main thread before starting workers.

For the API reference, run `cargo doc --no-deps --open` in the gpui-kms source tree.

## Compatibility

- **Reference hardware** — Intel HD Graphics 630 (i915), 1920×1080
  DisplayPort panel and I²C touchscreen on x86-64 Linux.
- **Display limits** — One window and one output per process. No rotation,
  mirroring or visible cursor. Display or seat loss may require a restart.
- **Input** — Keyboard and pointer support is experimental. Touch is the
  primary input method.

[Check your hardware](RUNNING.md#inspect-a-machine) ·
[More examples](RUNNING.md#explore-the-other-examples) ·
[Troubleshooting](RUNNING.md#troubleshooting-and-recovery) ·
[systemd setup](packaging/systemd/README.md)

## License

[MIT](LICENSE) for gpui-kms, its examples and the probe.
[Apache-2.0](LICENSE-APACHE) for the GPUI renderer and adapted code.
See [NOTICE](NOTICE) for attribution.
