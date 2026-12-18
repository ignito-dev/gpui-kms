# gpui-kms

Run one fullscreen [GPUI](https://gpui.rs/) window on Linux using DRM/KMS
and Vulkan direct display. No desktop, Wayland compositor or X server is
required.

**Experimental.** Use a dedicated machine with a recovery console.
The API may change, and losing display access may require a restart.

## Get started

Install the development packages for libinput, libseat, libudev and
libxkbcommon, along with a C linker and pkg-config. Add the backend to
your application's Cargo manifest.

```toml
[dependencies]
gpui-kms = "=0.1.0-experimental"
```

Copy the [touch counter](https://github.com/ignito-dev/gpui-kms/blob/v0.1.0-experimental/examples/standalone.rs)
to a new project's `src/main.rs`. Run `cargo run -- --check` to validate
the configuration without opening the display or input devices.

Use `gpui_kms::gpui` for your views and create the application on the main
thread before starting workers. Follow the [display setup and recovery guide](https://github.com/ignito-dev/gpui-kms/blob/v0.1.0-experimental/RUNNING.md)
before running on an active local text console.
