//! Inventory a Linux board and optionally exercise Vulkan direct display.

mod drm_probe;
mod input_probe;
mod report;
mod text;
mod vk_probe;

use std::{io::Write as _, path::PathBuf, process::ExitCode, time::Instant};

use gpui_kms_mode::{self as mode, Candidate, ModeChoice, Timing};
use report::{
    AcquireReport, Blocker, Connector, DrmDevice, Outcome, Report, Selection, VulkanDisplay,
    VulkanReport,
};

const USAGE: &str = "\
Usage: gpui-kms-probe [OPTIONS]

Options:
  --device PATH       Only probe this DRM device (e.g. /dev/dri/card1)
  --connector NAME    Only consider this connector (e.g. HDMI-A-1)
  --mode WxH@mHz      Require an exact common mode (e.g. 1280x720@59940)
  --acquire           Also take the display through Vulkan and create a display surface
                      (needs DRM master: run from a text console with no compositor)
  --present SECONDS   Like --acquire, then submit a colour cycle for SECONDS and measure
                      acquisition intervals (0 < SECONDS <= 600)
  --json              Print the report as JSON
  --text-from-json    Use alone to render a saved JSON report from stdin
                      (0 on successful rendering, even for a saved failure)
  -h, --help          Show this help

Exit status: 0 for successful checks, 2 for invalid arguments, report data or output errors.
All blockers are reported. The lowest code takes precedence:
  10 no DRM device            11 DRM device can't be opened   12 no connected connector
  20 no Vulkan loader         21 Vulkan display extensions missing
  22 no Vulkan device drives the DRM device                   23 vkGetDrmDisplayEXT failed
  24 no Vulkan mode matches a DRM mode                        25 no Vulkan plane for the display
  26 unsupported or unknown display orientation
  30 acquisition or surface creation failed                  31 presentation failed
  32 display release failed
A successful present submission does not verify a completed flip or visible pixels.
Display release does not verify console restoration.
";

#[derive(Default)]
struct Options {
    device: Option<PathBuf>,
    connector: Option<String>,
    mode: ModeChoice,
    acquire: bool,
    present_seconds: Option<f64>,
    json: bool,
}

fn exact_mode(value: &str) -> Result<ModeChoice, String> {
    let parse = || {
        let (size, rate) = value.split_once('@')?;
        let (width, height) = size.split_once('x')?;
        let positive = |s: &str| s.parse::<u32>().ok().filter(|&n| n > 0);
        Some(ModeChoice::Exact {
            w: positive(width)?,
            h: positive(height)?,
            mhz: positive(rate)?,
        })
    };
    parse().ok_or_else(|| "--mode needs WIDTHxHEIGHT@MILLIHERTZ".into())
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options::default();

    while let Some(arg) = args.next() {
        let mut value = |error: &str| {
            args.next()
                .filter(|v| !v.is_empty() && !v.starts_with('-'))
                .ok_or_else(|| error.to_string())
        };
        match arg.as_str() {
            "--device" => options.device = Some(value("--device needs a path")?.into()),
            "--connector" => options.connector = Some(value("--connector needs a name")?),
            "--mode" => options.mode = exact_mode(&value("--mode needs a value")?)?,
            "--acquire" => options.acquire = true,
            "--present" => {
                let seconds: f64 = value("--present needs a number of seconds")?
                    .parse()
                    .map_err(|_| "--present needs a number of seconds")?;
                if !(seconds > 0.0 && seconds <= 600.0) {
                    return Err("--present takes more than 0 and at most 600 seconds".into());
                }
                options.acquire = true;
                options.present_seconds = Some(seconds);
            }
            "--json" => options.json = true,
            "-h" | "--help" => {
                if print_stdout(USAGE).is_err() {
                    std::process::exit(2);
                }
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Ok(options)
}

fn print_stdout(text: &str) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
        .inspect_err(|error| {
            let _ = writeln!(std::io::stderr(), "gpui-kms-probe: writing stdout: {error}");
        })
}

fn main() -> ExitCode {
    let Ok(args) = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect::<Result<Vec<_>, _>>()
    else {
        eprintln!("gpui-kms-probe: arguments must be valid UTF-8");
        return ExitCode::from(2);
    };
    if args == ["--text-from-json"] {
        return match serde_json::from_reader::<_, Report>(std::io::stdin().lock()) {
            Ok(report) => match print_stdout(&text::render(&report)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::from(2),
            },
            Err(error) => {
                eprintln!("gpui-kms-probe: invalid JSON report: {error}");
                ExitCode::from(2)
            }
        };
    }
    if args.iter().any(|arg| arg == "--text-from-json") {
        eprintln!("gpui-kms-probe: --text-from-json must be used alone");
        return ExitCode::from(2);
    }
    let options = match parse_args(args.iter().cloned()) {
        Ok(options) => options,
        Err(message) => {
            let _ = writeln!(std::io::stderr(), "gpui-kms-probe: {message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let start = Instant::now();
    let mut report = probe(&options);
    report.args = args;
    report.exit_code = report.blocker_code();
    report.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    let output = if options.json {
        match serde_json::to_string_pretty(&report) {
            Ok(json) => json + "\n",
            Err(error) => {
                let _ = writeln!(std::io::stderr(), "gpui-kms-probe: {error}");
                return ExitCode::from(2);
            }
        }
    } else {
        text::render(&report)
    };
    match print_stdout(&output) {
        Ok(()) => ExitCode::from(report.exit_code),
        Err(_) => ExitCode::from(2),
    }
}

fn probe(options: &Options) -> Report {
    let mut report = Report {
        probe_version: env!("CARGO_PKG_VERSION").into(),
        inventory: Outcome::Failed,
        acquisition: if options.acquire {
            Outcome::Skipped
        } else {
            Outcome::NotRequested
        },
        release: if options.acquire {
            Outcome::Skipped
        } else {
            Outcome::NotRequested
        },
        presentation: if options.present_seconds.is_some() {
            Outcome::Skipped
        } else {
            Outcome::NotRequested
        },
        kernel: std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .ok()
            .map(|s| s.trim().to_string()),
        seat: input_probe::seat(),
        input_devices: input_probe::input_devices(),
        ..Default::default()
    };

    // DRM.
    let paths = match &options.device {
        Some(path) => vec![path.clone()],
        None => drm_probe::card_paths(),
    };
    let mut cards = Vec::new();
    for path in &paths {
        if options.acquire {
            eprintln!("DRM inventory: {}", path.display());
        }
        let (device, card) = drm_probe::probe_card(path);
        report.drm_devices.push(device);
        cards.push(card);
    }
    let target = target_connector(&report.drm_devices, options.connector.as_deref());
    if let Some((card, connector)) = target {
        let output = &report.drm_devices[card].connectors[connector];
        if let Some(orientation) = &output.panel_orientation
            && orientation != "Normal"
        {
            report.warn(format!(
                "{}: unsupported panel orientation {orientation}. The probe requests IDENTITY and leaves KMS rotation unchanged",
                output.name
            ));
        }
    }

    if report.drm_devices.is_empty() {
        report.block(Blocker::NoDrmDevice, "no DRM device (/dev/dri/card*) found");
    } else if report.drm_devices.iter().all(|d| d.open_error.is_some()) {
        let errors: Vec<String> = report
            .drm_devices
            .iter()
            .map(|d| format!("{}: {}", d.path, d.open_error.as_deref().unwrap_or("")))
            .collect();
        report.block(
            Blocker::DrmOpenFailed,
            format!(
                "no DRM device could be opened ({}). Add the user to the `video` group, or run \
                 under seatd/logind, which gpui-kms uses through libseat",
                errors.join("; ")
            ),
        );
    } else if target.is_none() {
        report.block(
            Blocker::NoConnectedConnector,
            match &options.connector {
                Some(name) => format!("connector {name} is not connected (or doesn't exist)"),
                None => "no DRM connector reported a connected display".to_string(),
            },
        );
    }
    for device in &report.drm_devices {
        if device.master_available == Some(false) {
            report.warnings.push(format!(
                "{}: DRM master unavailable. Check permissions and stop any compositor \
                 before running gpui-kms",
                device.path
            ));
        }
    }

    // Vulkan.
    if options.acquire {
        eprintln!("Vulkan inventory: loading drivers and enumerating physical devices");
    }
    let mut vulkan = VulkanReport::default();
    let vk = vk_probe::VkProbe::new(&mut vulkan);
    if let Some(vk) = &vk {
        vulkan.physical_devices = vk.physical_devices(&report.drm_devices);
    }
    if vulkan.load_error.is_some() {
        report.block(
            Blocker::VulkanLoaderMissing,
            format!(
                "the Vulkan loader (libvulkan.so.1) could not be loaded: {}",
                vulkan.load_error.as_deref().unwrap_or("")
            ),
        );
    } else if vulkan.instance_error.is_some() {
        report.block(
            Blocker::VulkanLoaderMissing,
            vulkan.instance_error.clone().unwrap_or_default(),
        );
    } else if let Some(ext) = &vulkan.instance_extensions
        && !ext.all()
    {
        let missing: Vec<&str> = [
            (ext.khr_surface, "VK_KHR_surface"),
            (ext.khr_display, "VK_KHR_display"),
            (ext.ext_direct_mode_display, "VK_EXT_direct_mode_display"),
            (ext.ext_acquire_drm_display, "VK_EXT_acquire_drm_display"),
        ]
        .into_iter()
        .filter(|(present, _)| !present)
        .map(|(_, name)| name)
        .collect();
        report.block(
            Blocker::VulkanDisplayExtensionsMissing,
            format!(
                "the Vulkan driver lacks {}: wgpu can't present directly to the display",
                missing.join(", ")
            ),
        );
    }

    if report.blockers.is_empty()
        && let (Some(vk), Some((card_index, connector_index))) = (&vk, target)
        && let Some(card) = &cards[card_index]
    {
        let device = &report.drm_devices[card_index];
        let mut display = None;
        match check_display(
            vk,
            &vulkan,
            device,
            card,
            connector_index,
            options,
            &mut display,
        ) {
            Ok(selection) => {
                report.inventory = Outcome::Passed;
                report.selection = Some(selection);
                if options.acquire {
                    record_checks(
                        &mut report,
                        display.as_ref().and_then(|d| d.acquire.as_ref()),
                        options.present_seconds.is_some(),
                    );
                }
            }
            Err((code, message)) => {
                report.block(
                    code,
                    format!(
                        "{} {}: {message}",
                        device.path, device.connectors[connector_index].name
                    ),
                );
            }
        }
        report.drm_devices[card_index].connectors[connector_index].vulkan = display;
    }
    report.vulkan = Some(vulkan);

    if !report.input_devices.is_empty() && report.input_devices.iter().all(|d| !d.readable) {
        report.warn(
            "input devices exist but none is readable by this user: gpui-kms opens them through \
             libseat (seatd or logind); without one, add the user to the `input` group",
        );
    }
    if report.input_devices.is_empty() {
        report.warn("no input devices found");
    }
    if report.seat.euid != 0 && !report.seat.seatd_socket && !report.seat.logind_running {
        report.warn(
            "neither seatd (/run/seatd.sock) nor logind is running: gpui-kms needs one of them to \
             run as a normal user",
        );
    }
    report
}

/// Cards are ordered by node number. Use a stable connector ID order within each card.
/// An explicit connector never falls back to another output.
fn target_connector(devices: &[DrmDevice], wanted: Option<&str>) -> Option<(usize, usize)> {
    devices.iter().enumerate().find_map(|(card, device)| {
        device
            .connectors
            .iter()
            .enumerate()
            .filter(|(_, c)| c.connected == Some(true) && wanted.is_none_or(|name| c.name == name))
            .min_by_key(|(_, c)| c.id)
            .map(|(connector, _)| (card, connector))
    })
}

fn check_display(
    vk: &vk_probe::VkProbe,
    vulkan: &VulkanReport,
    device: &DrmDevice,
    card: &drm_probe::Card,
    connector_index: usize,
    options: &Options,
    display: &mut Option<VulkanDisplay>,
) -> Result<Selection, (Blocker, String)> {
    let connector = &device.connectors[connector_index];
    let physical = vulkan
        .physical_devices
        .iter()
        .find(|pd| pd.drm_device.as_deref() == Some(&device.path))
        .ok_or_else(|| {
            (
                Blocker::NoVulkanDeviceForDrmDevice,
                "no matching Vulkan device reported by VK_EXT_physical_device_drm".into(),
            )
        })?;
    let display = display.insert(VulkanDisplay::default());
    if options.acquire {
        eprintln!(
            "Vulkan display lookup: {} {} on {}",
            device.path, connector.name, physical.name
        );
    }
    let target = vk
        .display_for_connector(physical.index, card, connector.id, display)
        .map_err(|error| {
            display.error = Some(error.clone());
            (Blocker::VulkanDisplayLookupFailed, error)
        })?;
    select_and_run(
        device,
        connector,
        &physical.name,
        options,
        display,
        |mode_index, indices| target.choose_plane(mode_index, indices),
        |mode_index, plane| vk.acquire(card, &target, mode_index, plane, options.present_seconds),
    )
}

fn select_and_run(
    device: &DrmDevice,
    connector: &Connector,
    gpu: &str,
    options: &Options,
    display: &mut VulkanDisplay,
    choose_plane: impl FnOnce(usize, &[u32]) -> Result<u32, String>,
    acquire: impl FnOnce(usize, u32) -> AcquireReport,
) -> Result<Selection, (Blocker, String)> {
    let drm = connector.modes.iter().map(|m| Candidate {
        timing: Timing {
            width: m.width.into(),
            height: m.height.into(),
            refresh_mhz: m.refresh_mhz,
        },
        current: m.current,
        preferred: m.preferred,
    });
    let matched = mode::select_mode(drm, &display.modes, options.mode).ok_or_else(|| {
        (
            Blocker::NoMatchingVulkanMode,
            format!(
                "no common DRM/Vulkan mode with exact dimensions and mHz for {:?}",
                options.mode
            ),
        )
    })?;
    match display.supported_transforms.as_deref() {
        Some(flags) if flags.iter().any(|flag| flag == "identity") => {}
        Some(flags) => {
            return Err((
                Blocker::UnsupportedOrientation,
                format!(
                    "unsupported orientation: display requires a transform other than IDENTITY ({flags:?})"
                ),
            ));
        }
        None => {
            return Err((
                Blocker::UnsupportedOrientation,
                "unknown orientation support: display did not report support for IDENTITY".into(),
            ));
        }
    }
    if display.plane_indices.is_empty() {
        return Err((
            Blocker::NoVulkanPlaneForDisplay,
            "no Vulkan display plane supports this display".into(),
        ));
    }
    let plane = choose_plane(matched.vulkan, &display.plane_indices)
        .map_err(|message| (Blocker::NoVulkanPlaneForDisplay, message))?;
    let selection = Selection {
        device: device.path.clone(),
        connector: connector.name.clone(),
        mode: connector.modes[matched.drm].clone(),
        reason: matched.reason.into(),
        vulkan_refresh_mhz: display.modes[matched.vulkan].refresh_mhz,
        vulkan_plane_index: plane,
        physical_device: gpu.to_owned(),
    };
    if options.acquire {
        eprintln!(
            "acquire {} {} {}x{}@{}mHz ({}) plane {plane} on {}",
            selection.device,
            selection.connector,
            selection.mode.width,
            selection.mode.height,
            selection.vulkan_refresh_mhz,
            selection.reason,
            selection.physical_device
        );
        display.acquire = Some(if device.master_available == Some(true) {
            acquire(matched.vulkan, plane)
        } else {
            AcquireReport {
                error: Some("DRM master unavailable, refusing display acquisition".into()),
                ..Default::default()
            }
        });
    }
    Ok(selection)
}

fn record_checks(report: &mut Report, acquire: Option<&AcquireReport>, timed: bool) {
    report.acquisition = Outcome::Failed;
    let Some(acquire) = acquire else {
        report.block(Blocker::AcquireFailed, "missing acquisition result");
        return;
    };
    if let Some(error) = &acquire.error {
        report.block(Blocker::AcquireFailed, error);
    } else if !acquire.acquired || acquire.surface.is_none() {
        report.block(
            Blocker::AcquireFailed,
            "missing display surface creation result",
        );
    } else {
        report.acquisition = Outcome::Passed;
        if timed {
            let error = match &acquire.present {
                None => Some("missing presentation result"),
                Some(present) if present.error.is_some() => present.error.as_deref(),
                Some(present) if present.swapchain.is_none() => {
                    Some("missing swapchain creation result")
                }
                Some(present) if present.submitted_presents == 0 => Some("no presents submitted"),
                Some(_) => None,
            };
            if let Some(error) = error {
                report.presentation = Outcome::Failed;
                report.block(Blocker::PresentFailed, error);
            } else {
                report.presentation = Outcome::Passed;
            }
        }
    }
    if let Some(error) = &acquire.release_error {
        report.release = Outcome::Failed;
        report.block(Blocker::ReleaseFailed, error);
    } else if acquire.acquired {
        report.release = Outcome::Passed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use report::{Mode, PresentReport, SurfaceReport, SwapchainReport};

    fn created_surface() -> SurfaceReport {
        SurfaceReport {
            mode_index: 1,
            mode: Timing {
                width: 1280,
                height: 720,
                refresh_mhz: 59940,
            },
            plane_index: 5,
            plane_stack_index: 2,
            extent: (1280, 720),
            transform: "IDENTITY".into(),
            alpha_mode: "OPAQUE".into(),
            global_alpha: 1.0,
        }
    }

    fn created_swapchain() -> SwapchainReport {
        SwapchainReport {
            format: "B8G8R8A8_UNORM".into(),
            color_space: "SRGB_NONLINEAR".into(),
            extent: (1280, 720),
            min_image_count: 2,
            image_count: Some(3),
            present_mode: "FIFO".into(),
            composite_alpha: "PRE_MULTIPLIED".into(),
            pre_transform: "IDENTITY".into(),
        }
    }

    fn connector(name: &str, id: u32, connected: bool) -> Connector {
        Connector {
            name: name.into(),
            id,
            connected: Some(connected),
            ..Default::default()
        }
    }

    #[test]
    fn connector_choice_is_stable_and_respects_explicit_requests() {
        let cards = [
            DrmDevice {
                connectors: vec![
                    connector("HDMI-A-1", 9, true),
                    connector("DP-1", 2, false),
                    connector("eDP-1", 4, true),
                ],
                ..Default::default()
            },
            DrmDevice {
                connectors: vec![connector("DSI-1", 1, true)],
                ..Default::default()
            },
        ];
        assert_eq!(target_connector(&cards, None), Some((0, 2)));
        assert_eq!(target_connector(&cards, Some("HDMI-A-1")), Some((0, 0)));
        assert_eq!(target_connector(&cards, Some("DSI-1")), Some((1, 0)));
        assert_eq!(target_connector(&cards, Some("DP-1")), None);
        assert_eq!(target_connector(&cards, Some("absent")), None);
    }

    #[test]
    fn acquisition_uses_reported_mode_and_plane_and_preserves_a_failed_run() {
        let mut connector = connector("eDP-1", 4, true);
        connector.modes = vec![Mode {
            name: "1280x720".into(),
            width: 1280,
            height: 720,
            refresh_mhz: 59940,
            vrefresh: 60,
            preferred: false,
            current: false,
            interlaced: false,
        }];
        let device = DrmDevice {
            master_available: Some(true),
            path: "/dev/dri/card2".into(),
            ..Default::default()
        };
        let options = Options {
            acquire: true,
            present_seconds: Some(1.0),
            ..Default::default()
        };
        let common = Timing {
            width: 1280,
            height: 720,
            refresh_mhz: 59940,
        };
        let modes = [
            Timing {
                refresh_mhz: 60000,
                ..common
            },
            common,
        ];
        let mut display = VulkanDisplay {
            modes: modes.to_vec(),
            supported_transforms: Some(vec!["identity".into()]),
            plane_indices: vec![3, 5],
            ..Default::default()
        };
        let selection = select_and_run(
            &device,
            &connector,
            "gpu",
            &options,
            &mut display,
            |index, planes| {
                assert_eq!(index, 1);
                Ok(planes[1])
            },
            |index, plane| {
                assert_eq!((index, plane), (1, 5));
                AcquireReport {
                    acquired: true,
                    surface: Some(created_surface()),
                    present: Some(PresentReport {
                        swapchain: Some(created_swapchain()),
                        submitted_presents: 2,
                        seconds: 0.5,
                        elapsed_ms: 501.0,
                        error: Some("vkAcquireNextImageKHR: TIMEOUT".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            },
        )
        .unwrap();
        let mut report = Report {
            inventory: Outcome::Passed,
            selection: Some(selection),
            ..Default::default()
        };
        record_checks(&mut report, display.acquire.as_ref(), true);
        assert_eq!(report.acquisition, Outcome::Passed);
        assert_eq!(report.presentation, Outcome::Failed);
        report.exit_code = report.blocker_code();
        assert_eq!(report.exit_code, 31);
        connector.vulkan = Some(display);
        report.drm_devices.push(DrmDevice {
            connectors: vec![connector],
            ..device
        });
        let json = serde_json::to_string(&report).unwrap();
        let data: serde_json::Value = serde_json::from_str(&json).unwrap();
        let acquire = &data["drm_devices"][0]["connectors"][0]["vulkan"]["acquire"];
        assert_eq!(acquire["surface"]["mode"]["refresh_mhz"], 59940);
        assert_eq!(
            acquire["surface"]["plane_index"],
            data["selection"]["vulkan_plane_index"]
        );
        assert_eq!(acquire["surface"]["plane_stack_index"], 2);
        let present = &acquire["present"];
        assert_eq!(present["swapchain"]["image_count"], 3);
        assert_eq!(present["submitted_presents"], 2);
        for field in ["completed_flips", "visible_pixels"] {
            assert!(present.get(field).unwrap().is_null());
        }
        let rendered = text::render(&serde_json::from_str(&json).unwrap());
        assert_eq!(rendered, text::render(&report));
        assert!(
            rendered
                .contains("vkAcquireNextImageKHR: TIMEOUT after 501.00 ms, 2 submitted presents")
        );
        assert!(rendered.contains("completed flips unknown, visible pixels unknown"));
        assert!(
            rendered.contains("plane 5 stack 2, extent 1280x720, transform IDENTITY, alpha OPAQUE")
        );
        assert!(rendered.contains("B8G8R8A8_UNORM/SRGB_NONLINEAR, extent 1280x720, 3 images (requested minimum 2), FIFO, composite alpha PRE_MULTIPLIED, pre-transform IDENTITY"));
        assert_eq!(rendered.matches("1280x720 @ 59940 mHz").count(), 2);
    }

    #[test]
    fn unavailable_master_prevents_acquisition() {
        let mut connector = connector("DSI-1", 2, true);
        connector.modes.push(Mode {
            name: "800x480".into(),
            width: 800,
            height: 480,
            refresh_mhz: 60000,
            vrefresh: 60,
            preferred: true,
            current: false,
            interlaced: false,
        });
        let mut display = VulkanDisplay {
            modes: vec![Timing {
                width: 800,
                height: 480,
                refresh_mhz: 60000,
            }],
            plane_indices: vec![0],
            ..Default::default()
        };
        for transforms in [None, Some(vec!["rotate_90".into()])] {
            display.supported_transforms = transforms;
            let (code, message) = select_and_run(
                &DrmDevice::default(),
                &connector,
                "gpu",
                &Options::default(),
                &mut display,
                |_, _| unreachable!(),
                |_, _| unreachable!(),
            )
            .unwrap_err();
            assert_eq!(code, Blocker::UnsupportedOrientation);
            assert!(message.contains("IDENTITY"));
        }
        display.supported_transforms = Some(vec!["identity".into()]);
        for available in [Some(false), None] {
            let device = DrmDevice {
                master_available: available,
                ..Default::default()
            };
            let options = Options {
                acquire: true,
                present_seconds: Some(1.0),
                ..Default::default()
            };
            select_and_run(
                &device,
                &connector,
                "gpu",
                &options,
                &mut display,
                |_, planes| Ok(planes[0]),
                |_, _| panic!("must not call Vulkan acquisition"),
            )
            .unwrap();
            let mut report = Report {
                presentation: Outcome::Skipped,
                ..Default::default()
            };
            record_checks(&mut report, display.acquire.as_ref(), true);
            assert_eq!(report.blocker_code(), 30);
            assert_eq!(report.presentation, Outcome::Skipped);
        }
    }

    #[test]
    fn submission_and_release_have_independent_outcomes() {
        for (count, release_failed, code) in [
            (None, false, 31),
            (Some(0), false, 31),
            (Some(1), false, 0),
            (Some(1), true, 32),
            (Some(0), true, 31),
        ] {
            let mut report = Report::default();
            let acquire = AcquireReport {
                acquired: true,
                surface: Some(created_surface()),
                present: count.map(|submitted_presents| PresentReport {
                    swapchain: Some(created_swapchain()),
                    submitted_presents,
                    ..Default::default()
                }),
                release_error: release_failed.then(|| "vkReleaseDisplayEXT failed".into()),
                ..Default::default()
            };
            record_checks(&mut report, Some(&acquire), true);
            assert_eq!(report.blocker_code(), code);
            assert_eq!(report.acquisition, Outcome::Passed);
            assert_eq!(report.presentation == Outcome::Passed, count == Some(1));
            assert_eq!(report.release == Outcome::Failed, release_failed);
            assert_eq!(
                report.blockers.len(),
                usize::from(release_failed) + usize::from(code == 31)
            );
        }
    }

    #[test]
    fn surface_failure_and_release_failure_are_both_retained() {
        let mut report = Report {
            presentation: Outcome::Skipped,
            ..Default::default()
        };
        let acquire = AcquireReport {
            acquired: true,
            error: Some("vkCreateDisplayPlaneSurfaceKHR failed".into()),
            release_error: Some("vkReleaseDisplayEXT failed".into()),
            ..Default::default()
        };
        record_checks(&mut report, Some(&acquire), true);
        assert_eq!(report.blocker_code(), 30);
        assert_eq!(report.blockers.len(), 2);
        assert_eq!(report.blockers[1].code, Blocker::ReleaseFailed);
        assert_eq!(report.presentation, Outcome::Skipped);
        assert_eq!(report.release, Outcome::Failed);
    }
}
