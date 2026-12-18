# gpui-kms

Run a [GPUI](https://gpui.rs/) application fullscreen on a Linux display
without a desktop, Wayland compositor or X server. gpui-kms uses Vulkan
direct display with DRM/KMS, libseat for device access and libinput for
touch, keyboard and pointer events.

**Experimental · 0.1.0-experimental.1** · One process, one window, one output.
Use a dedicated machine with a recovery console. The API can change, and
display loss may require a restart. This release is for evaluation only.

![The standalone example with a large touch counter and a separate Exit button](assets/standalone.png)

*The standalone example rendered offscreen with GPUI and wgpu.*

## Try the counter

Choose the native bundle to run the examples on x86-64 Linux with glibc
2.35 or later. Choose the source archive to build your own application.
Before extracting a download, put `SHA256SUMS` beside it and follow
[Verify a download](RUNNING.md#verify-a-download).

### Native bundle

From the extracted directory, inspect the command and configuration
without opening the display, seat or input devices.

```sh
./bin/standalone --help
./bin/standalone --check
```

### Source archive or Git checkout

Use Rust 1.100.1, a C linker, pkg-config and development packages for
libinput, libseat, libudev and libxkbcommon. On Debian-based systems the
native build dependencies are available with the following command.

```sh
sudo apt install build-essential pkg-config libinput-dev libseat-dev libudev-dev libxkbcommon-dev
```

From the project root, build the counter and check the configuration.

```sh
cargo build --release --locked --example standalone
./target/release/examples/standalone --check
```

The source includes the display mode selector and a modified GPUI renderer.
Cargo downloads the remaining dependencies from crates.io. No vendor script
or downstream Cargo patch is needed.

### Run on a display

Follow the [display setup and recovery guide](RUNNING.md) before taking
over a screen. Identify the connected output, sign in on an active local
text console and set both output variables. The guide includes a timed
launch and explains how to return to the console.

Tap the counter to increment it. Tap **EXIT**, then **CONFIRM EXIT** to
close the window. The `hello` example also demonstrates press cancellation,
scrolling and animation.

## Use gpui-kms in your application

Place the extracted source beside your application and add a path dependency
to your application's Cargo manifest. Adjust the path for a Git checkout.

```toml
[dependencies]
gpui-kms = { path = "../gpui-kms-0.1.0-experimental.1" }
```

For a runnable starting point, copy `examples/standalone.rs` from the
source package into an empty binary project's `src/main.rs`. Run
`cargo run -- --check` there. The example uses only gpui-kms and its
`gpui` re-export, so you can replace the counter with your own view.

When adapting an existing GPUI application, construct the platform on
the main thread before starting workers. Use the card and connector you
identified on your machine.

```rust
use gpui_kms::{KmsOptions, application, require_local_text_console};

fn build_app() -> Result<gpui_kms::gpui::Application, Box<dyn std::error::Error>> {
    require_local_text_console()?;
    let options = KmsOptions {
        device: Some("/dev/dri/card1".into()),
        connector: Some("DP-1".into()),
        ..Default::default()
    };
    Ok(application(options)?)
}
```

Call `run` on the returned application and open one GPUI window. Use
`gpui_kms::gpui` throughout your view code to share GPUI 0.3.0 with the
backend. The examples read environment variables. Library callers set
`KmsOptions` directly. Run `cargo doc --no-deps --open` in the source tree
for the API reference.

## Compatibility

The reference configuration is x86-64 Linux with Intel HD Graphics 630,
i915, a DisplayPort panel at 1920×1080 and an I²C touchscreen. Other GPUs,
ARM boards, keyboard and pointer interactions need independent evaluation.
The backend does not draw a pointer cursor. Rotation, multiple windows,
mirroring and seamless hotplug or seat recovery are outside this release.

Use `gpui-kms-probe` to [inspect a machine](RUNNING.md#inspect-a-machine)
before opening a window. The probe can build independently of GPUI.
The [systemd example](packaging/systemd/README.md) explains how to
supervise a dedicated panel manually.

## License

The backend, examples and probe use the [MIT license](LICENSE), with
[Apache-2.0](LICENSE-APACHE) for the GPUI renderer and adapted code.
See [NOTICE](NOTICE) for attribution and changes.
