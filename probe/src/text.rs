//! Human-readable rendering of a [`Report`].

use std::fmt::Write as _;

use crate::report::{Outcome, Report, VulkanDisplay};

fn yes(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn capability(value: Option<bool>) -> &'static str {
    value.map_or("unknown", yes)
}

fn list(values: Option<&[String]>) -> String {
    match values {
        None => "unknown".into(),
        Some([]) => "none".into(),
        Some(values) => values.join(", "),
    }
}

fn outcome(value: &Outcome) -> &'static str {
    match value {
        Outcome::NotRequested => "not requested",
        Outcome::Skipped => "skipped",
        Outcome::Passed => "passed",
        Outcome::Failed => "failed",
    }
}

pub fn render(report: &Report) -> String {
    let mut out = String::new();
    let o = &mut out;
    let _ = writeln!(o, "gpui-kms-probe {}", report.probe_version);
    let _ = writeln!(o, "arguments {:?}", report.args);
    if let Some(kernel) = &report.kernel {
        let _ = writeln!(o, "kernel {kernel}");
    }

    let seat = &report.seat;
    let _ = writeln!(o, "\n== Session");
    let _ = writeln!(
        o,
        "euid {}  groups [{}]  active VT {}",
        seat.euid,
        seat.user_groups.join(", "),
        seat.active_vt.as_deref().unwrap_or("?")
    );
    let _ = writeln!(
        o,
        "XDG_SESSION_ID {}  XDG_SEAT {}  XDG_VTNR {}  seatd {}  logind {}",
        seat.xdg_session_id.as_deref().unwrap_or("-"),
        seat.xdg_seat.as_deref().unwrap_or("-"),
        seat.xdg_vtnr.as_deref().unwrap_or("-"),
        yes(seat.seatd_socket),
        yes(seat.logind_running)
    );

    let _ = writeln!(o, "\n== DRM devices");
    if report.drm_devices.is_empty() {
        let _ = writeln!(o, "(none)");
    }
    for device in &report.drm_devices {
        let _ = writeln!(
            o,
            "{}  driver {} {} ({})",
            device.path,
            device.driver.as_deref().unwrap_or("?"),
            device.driver_version.as_deref().unwrap_or("unknown"),
            device.driver_description.as_deref().unwrap_or("")
        );
        if let Some(error) = &device.open_error {
            let _ = writeln!(o, "  open failed: {error}");
            continue;
        }
        let _ = writeln!(
            o,
            "  atomic {}  dumb buffers {}  cursor {}  master available {}",
            capability(device.atomic),
            capability(device.dumb_buffers),
            device
                .cursor_size
                .map_or("unknown".to_string(), |(w, h)| format!("{w}x{h}")),
            capability(device.master_available)
        );
        let _ = writeln!(
            o,
            "  PRIME DMA-BUF import {}  export {}  ADDFB2 modifiers {}",
            capability(device.prime_import),
            capability(device.prime_export),
            capability(device.addfb2_modifiers)
        );
        for error in &device.query_errors {
            let _ = writeln!(o, "  query failed: {error}");
        }
        for connector in &device.connectors {
            let _ = writeln!(
                o,
                "  connector {} (id {}): {}{}{}, subpixel {}",
                connector.name,
                connector.id,
                match connector.connected {
                    Some(true) => "connected",
                    Some(false) => "disconnected",
                    None => "unknown",
                },
                connector
                    .physical_size_mm
                    .map_or(", size unknown".to_string(), |(w, h)| format!(
                        ", {w}x{h} mm"
                    )),
                connector
                    .crtc
                    .map_or(String::new(), |c| format!(", on CRTC {c}")),
                connector.subpixel
            );
            let _ = writeln!(
                o,
                "    panel orientation: {}",
                connector.panel_orientation.as_deref().unwrap_or("unknown")
            );
            for mode in &connector.modes {
                let _ = writeln!(
                    o,
                    "    {:>4}x{:<4} @ {:>7.3} Hz  {:<12}{}{}{}",
                    mode.width,
                    mode.height,
                    f64::from(mode.refresh_mhz) / 1000.0,
                    mode.name,
                    if mode.preferred { " preferred" } else { "" },
                    if mode.current { " CURRENT" } else { "" },
                    if mode.interlaced { " interlaced" } else { "" },
                );
            }
            if let Some(vulkan) = &connector.vulkan {
                render_vulkan_display(o, vulkan);
            }
        }
        for crtc in &device.crtcs {
            let _ = writeln!(
                o,
                "  CRTC {}: {}{}",
                crtc.id,
                crtc.mode.as_deref().unwrap_or("off"),
                crtc.framebuffer
                    .map_or(String::new(), |fb| format!(", fb {fb}"))
            );
        }
        for plane in &device.planes {
            let _ = writeln!(
                o,
                "  plane {} {:<8} crtc {:<5} possible [{}]  {} formats{}{}  rotation [{}]",
                plane.id,
                plane.kind,
                plane.crtc.map_or("-".to_string(), |c| c.to_string()),
                plane
                    .possible_crtcs
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
                plane.format_count,
                if plane.xrgb8888 { " XR24" } else { "" },
                if plane.argb8888 { " AR24" } else { "" },
                list(plane.rotation.as_deref())
            );
            let _ = writeln!(
                o,
                "    current rotation [{}]  formats [{}]",
                list(plane.current_rotation.as_deref()),
                plane.formats.join(", ")
            );
            match plane.modifiers.as_deref() {
                Some(entries) if !entries.is_empty() => {
                    for entry in entries {
                        let _ = writeln!(
                            o,
                            "    modifier {} [{}]",
                            entry.modifier,
                            entry.formats.join(", ")
                        );
                    }
                }
                Some(_) => {
                    let _ = writeln!(o, "    modifiers none");
                }
                None => {
                    let _ = writeln!(o, "    modifiers unknown");
                }
            }
        }
    }

    let _ = writeln!(o, "\n== Vulkan");
    match &report.vulkan {
        None => {
            let _ = writeln!(o, "(not probed)");
        }
        Some(vulkan) => {
            if let Some(error) = &vulkan.load_error {
                let _ = writeln!(o, "loader: {error}");
            } else if let Some(ext) = &vulkan.instance_extensions {
                let _ = writeln!(
                    o,
                    "loader {}  VK_KHR_surface {}  VK_KHR_display {}  VK_EXT_direct_mode_display {}  VK_EXT_acquire_drm_display {}",
                    vulkan.loader_version.as_deref().unwrap_or("?"),
                    yes(ext.khr_surface),
                    yes(ext.khr_display),
                    yes(ext.ext_direct_mode_display),
                    yes(ext.ext_acquire_drm_display)
                );
            }
            if let Some(error) = &vulkan.instance_error {
                let _ = writeln!(o, "instance: {error}");
            }
            for device in &vulkan.physical_devices {
                let _ = writeln!(
                    o,
                    "[{}] {} ({}, Vulkan {})  driver {} {}",
                    device.index,
                    device.name,
                    device.kind,
                    device.api_version,
                    device.driver.as_deref().unwrap_or("?"),
                    device.driver_info.as_deref().unwrap_or("")
                );
                let _ = writeln!(
                    o,
                    "    vendor {:#06x}  device {:#06x}  driver version (raw) {:#010x}",
                    device.vendor_id, device.device_id, device.driver_version
                );
                let _ = writeln!(
                    o,
                    "    Vulkan extensions: external memory DMA-BUF {}  external memory FD {}  image DRM format modifier {}",
                    capability(device.external_memory_dma_buf),
                    capability(device.external_memory_fd),
                    capability(device.image_drm_format_modifier)
                );
                if let Some(error) = &device.extension_error {
                    let _ = writeln!(o, "    {error}");
                }
                let _ = writeln!(
                    o,
                    "    swapchain {}  VK_EXT_physical_device_drm {}  DRM primary {}  render {}  drives {}",
                    capability(device.swapchain),
                    capability(device.physical_device_drm),
                    device
                        .drm_primary
                        .map_or("-".to_string(), |(a, b)| format!("{a}:{b}")),
                    device
                        .drm_render
                        .map_or("-".to_string(), |(a, b)| format!("{a}:{b}")),
                    device.drm_device.as_deref().unwrap_or("-")
                );
            }
        }
    }

    let _ = writeln!(o, "\n== Input devices");
    if report.input_devices.is_empty() {
        let _ = writeln!(o, "(none)");
    }
    for device in &report.input_devices {
        let _ = writeln!(
            o,
            "{:<20} {:<10} {:<28} {}{}",
            device.devnode,
            device.seat,
            device.kinds.join(","),
            device.name.as_deref().unwrap_or("?"),
            if device.readable {
                ""
            } else {
                "  (not readable)"
            }
        );
        let _ = writeln!(
            o,
            "    bus {}  udev touchscreen {}  LIBINPUT_CALIBRATION_MATRIX {}  WL_OUTPUT {}",
            device.bus.as_deref().unwrap_or("unknown"),
            capability(device.touchscreen),
            device.calibration_matrix.as_deref().unwrap_or("unknown"),
            device.output_name.as_deref().unwrap_or("unknown")
        );
        if let Some(axes) = &device.axes {
            for axis in axes {
                let _ = writeln!(
                    o,
                    "    {} {}..{}  resolution {}",
                    axis.name, axis.minimum, axis.maximum, axis.resolution
                );
            }
        } else {
            let _ = writeln!(o, "    absolute axes unknown");
        }
    }

    let _ = writeln!(o, "\n== Verdict");
    if let Some(selection) = &report.selection {
        let _ = writeln!(
            o,
            "selected {} {} {}x{} @ {} mHz ({}) on Vulkan plane {} ({})",
            selection.device,
            selection.connector,
            selection.mode.width,
            selection.mode.height,
            selection.vulkan_refresh_mhz,
            selection.reason,
            selection.vulkan_plane_index,
            selection.physical_device
        );
    }
    for warning in &report.warnings {
        let _ = writeln!(o, "warning: {warning}");
    }
    for blocker in &report.blockers {
        let _ = writeln!(o, "BLOCKER [{}]: {}", blocker.code as i32, blocker.message);
    }
    let _ = writeln!(
        o,
        "inventory {}  acquisition {}  presentation {}  display release {}  elapsed {:.2} ms  exit {}",
        outcome(&report.inventory),
        outcome(&report.acquisition),
        outcome(&report.presentation),
        outcome(&report.release),
        report.elapsed_ms,
        report.exit_code
    );
    out
}

fn render_vulkan_display(o: &mut String, display: &VulkanDisplay) {
    if let Some(error) = &display.error {
        let _ = writeln!(o, "    Vulkan: {error}");
    }
    let _ = writeln!(
        o,
        "    Vulkan display {:?}  {}  transforms [{}]  planes [{}]",
        display.name.as_deref().unwrap_or("?"),
        display
            .physical_resolution
            .map_or("unknown".to_string(), |(w, h)| format!("{w}x{h}")),
        list(display.supported_transforms.as_deref()),
        display
            .plane_indices
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    );
    let _ = writeln!(
        o,
        "    Vulkan physical size {}",
        display
            .physical_dimensions_mm
            .map_or("unknown".to_string(), |(w, h)| format!("{w}x{h} mm"))
    );
    let modes: Vec<String> = display
        .modes
        .iter()
        .map(|m| format!("{}x{}@{}", m.width, m.height, m.refresh_mhz))
        .collect();
    let _ = writeln!(o, "    Vulkan modes (mHz): {}", modes.join(" "));
    if let Some(acquire) = &display.acquire {
        let _ = writeln!(
            o,
            "    acquire: {} after {:.2} ms",
            acquire.error.as_deref().unwrap_or("ok"),
            acquire.elapsed_ms
        );
        if let Some(surface) = &acquire.surface {
            let _ = writeln!(
                o,
                "    created surface: mode [{}] {}x{} @ {} mHz, plane {} stack {}, extent {}x{}, transform {}, alpha {} (global {})",
                surface.mode_index,
                surface.mode.width,
                surface.mode.height,
                surface.mode.refresh_mhz,
                surface.plane_index,
                surface.plane_stack_index,
                surface.extent.0,
                surface.extent.1,
                surface.transform,
                surface.alpha_mode,
                surface.global_alpha
            );
        }
        if acquire.error.is_none() {
            let count = |v: Option<u32>| v.map_or("unknown".to_string(), |n| n.to_string());
            let _ = writeln!(
                o,
                "    images {}..{}  usage {}",
                count(acquire.min_image_count),
                if acquire.max_image_count == Some(0) {
                    "unbounded".into()
                } else {
                    count(acquire.max_image_count)
                },
                acquire.supported_usage.as_deref().unwrap_or("unknown")
            );
            let _ = writeln!(o, "    formats: {}", list(acquire.formats.as_deref()));
            let _ = writeln!(
                o,
                "    present modes: {}",
                list(acquire.present_modes.as_deref())
            );
        }
        for error in &acquire.query_errors {
            let _ = writeln!(o, "    query failed: {error}");
        }
        if let Some(present) = &acquire.present {
            if let Some(chain) = &present.swapchain {
                let _ = writeln!(
                    o,
                    "    created swapchain: {}/{}, extent {}x{}, {} images (requested minimum {}), {}, composite alpha {}, pre-transform {}",
                    chain.format,
                    chain.color_space,
                    chain.extent.0,
                    chain.extent.1,
                    chain
                        .image_count
                        .map_or("unknown".to_string(), |n| n.to_string()),
                    chain.min_image_count,
                    chain.present_mode,
                    chain.composite_alpha,
                    chain.pre_transform
                );
            }
            let _ = writeln!(
                o,
                "    present: {} after {:.2} ms, {} submitted presents in {:.3} s, completed flips {}, visible pixels {}",
                present.error.as_deref().unwrap_or("ok"),
                present.elapsed_ms,
                present.submitted_presents,
                present.seconds,
                present
                    .completed_flips
                    .map_or("unknown".to_string(), |n| n.to_string()),
                capability(present.visible_pixels)
            );
            let ms = |v: Option<f64>| v.map_or("unknown".to_string(), |v| format!("{v:.2} ms"));
            let _ = writeln!(
                o,
                "    acquisition interval mean {} (min {}, max {}), first successful vkQueuePresentKHR return after {}",
                ms(present.mean_interval_ms),
                ms(present.min_interval_ms),
                ms(present.max_interval_ms),
                ms(present.time_to_first_present_ms)
            );
        }
        if let Some(error) = &acquire.release_error {
            let _ = writeln!(o, "    release failed: {error}");
        }
    }
}
