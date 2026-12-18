//! One acquired Vulkan display on the instance shared with GPUI.
use crate::{DrmOutput, KmsDisplay, KmsOptions, Timing, event_loop::LoopControl};
use anyhow::{Context, Result, anyhow, bail, ensure};
use ash::{ext, khr, vk};
use gpui::{DevicePixels, Scene, size};
use gpui_renderer_wgpu::{GpuContext, WgpuRenderer, WgpuSurfaceConfig};
use std::{
    cell::{Ref, RefCell},
    ffi::{CStr, OsStr},
    os::fd::{AsFd, AsRawFd, BorrowedFd, IntoRawFd, RawFd},
    panic::{AssertUnwindSafe, catch_unwind},
    rc::Rc,
};
use wgpu::hal::api::Vulkan;

// wgpu-hal 31 uses expect even on ordinary display acquisition failures.
// Only contain unwinding Rust panics. Never retry on the affected instance.
fn driver_call<T>(stage: &str, call: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(call))
        .unwrap_or_else(|payload| {
            let message = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("unknown panic");
            Err(anyhow!("driver path panicked: {message}"))
        })
        .with_context(|| stage.to_owned())
}

fn check_master(fd: BorrowedFd<'_>) -> Result<()> {
    // Like drmIsMaster: AUTH_MAGIC is master-only and zero is never valid.
    // Require EINVAL specifically. Never try SET_MASTER behind libseat's back.
    match drm_ffi::auth::auth_magic_token(fd, 0) {
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        Err(e) => Err(e).context("cannot confirm DRM master on the libseat fd"),
        Ok(_) => bail!("DRM unexpectedly accepted magic zero"),
    }
}

const FIRST_TOUCH_TRACE: &str = "GPUI_KMS_TRACE_FIRST_TOUCH";

fn first_touch_trace_enabled(value: Option<&OsStr>) -> bool {
    value == Some(OsStr::new("1"))
}

fn display_timing_enabled(enabled: &[&CStr]) -> bool {
    enabled.contains(&ash::google::display_timing::NAME)
}

// Opt-in launch-time A/B marker. Read-only HAL access observes what wgpu
// enabled; this never requests extensions or changes driver configuration.
fn trace_first_touch(device: &wgpu::Device) {
    if !first_touch_trace_enabled(std::env::var_os(FIRST_TOUCH_TRACE).as_deref()) {
        return;
    }
    // SAFETY: query the live device's enabled extensions only. The HAL guard
    // is dropped before reading the clock or logging.
    let google_display_timing_enabled = unsafe { device.as_hal::<Vulkan>() }
        .is_some_and(|device| display_timing_enabled(device.enabled_device_extensions()));
    let Ok(now) = crate::clock(libc::CLOCK_MONOTONIC) else {
        return;
    };
    log::info!(
        target: "gpui_kms::first_touch",
        "GPUI_KMS_FIRST_TOUCH stage=display_timing monotonic_ns={} google_display_timing_enabled={}",
        now.as_nanos(),
        u8::from(google_display_timing_enabled)
    );
}

fn check_extensions(enabled: &[&CStr]) -> Result<()> {
    for required in [
        khr::surface::NAME,
        khr::display::NAME,
        ext::direct_mode_display::NAME,
        ext::acquire_drm_display::NAME,
    ] {
        ensure!(
            enabled.contains(&required),
            "wgpu instance missing {required:?}"
        );
    }
    Ok(())
}

// wgpu-hal 31.0.1 (vulkan/drm.rs) compares both packed device IDs on
// every enumerated GPU, ignoring extension and has_* flags. It takes the
// last match. Refuse any match we couldn't use as the seat's primary.
fn matches_drm(
    props: &vk::PhysicalDeviceDrmPropertiesEXT<'_>,
    dev: libc::dev_t,
    advertises_drm: bool,
) -> Result<bool> {
    let primary = libc::makedev(props.primary_major as _, props.primary_minor as _);
    let render = libc::makedev(props.render_major as _, props.render_minor as _);
    if dev != primary && dev != render {
        return Ok(false);
    }
    ensure!(
        advertises_drm
            && props.has_primary == vk::TRUE
            && props.primary_major == i64::from(libc::major(dev))
            && props.primary_minor == i64::from(libc::minor(dev)),
        "wgpu HAL matches {}:{} on a GPU without that advertised DRM primary",
        libc::major(dev),
        libc::minor(dev)
    );
    Ok(true)
}

struct DrmPrimary {
    dev: libc::dev_t,
}

impl DrmPrimary {
    fn from_seat(fd: BorrowedFd<'_>) -> Result<Self> {
        let mut stat = std::mem::MaybeUninit::uninit();
        // SAFETY: fstat initializes stat on success, fd stays borrowed.
        if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error()).context("fstat seat DRM card");
        }
        // SAFETY: successful fstat above.
        let dev = unsafe { stat.assume_init() }.st_rdev;
        Ok(Self { dev })
    }

    fn instance_descriptor() -> wgpu::InstanceDescriptor {
        wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        }
    }

    fn check_gpu(gpu: &vk::PhysicalDeviceProperties, name: &str) -> Result<()> {
        ensure!(
            gpu.device_type != vk::PhysicalDeviceType::CPU,
            "software device {name}"
        );
        Ok(())
    }
}

fn physical_device(vk: &ash::Instance, primary: &DrmPrimary) -> Result<vk::PhysicalDevice> {
    let dev = primary.dev;
    let mut matched = None;
    // SAFETY: instance is live and these physical devices belong to it.
    for device in
        unsafe { vk.enumerate_physical_devices() }.context("vkEnumeratePhysicalDevices")?
    {
        // SAFETY: queried handles are from the enumeration above.
        let extensions = unsafe { vk.enumerate_device_extension_properties(device) }
            .context("vkEnumerateDeviceExtensionProperties")?;
        let has = |name| {
            extensions
                .iter()
                .any(|e| e.extension_name_as_c_str().ok() == Some(name))
        };
        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
        // SAFETY: Vulkan 1.1, live device and output chain. As in HAL,
        // unrecognized pNext structures are ignored by the driver.
        unsafe { vk.get_physical_device_properties2(device, &mut props) };
        let gpu = props.properties;
        if matches_drm(&drm, dev, has(ext::physical_device_drm::NAME))? {
            let name = gpu.device_name_as_c_str()?.to_string_lossy();
            log::info!(
                "Vulkan primary {}:{} GPU={name} driver_version={:#x}",
                drm.primary_major,
                drm.primary_minor,
                gpu.driver_version
            );
            DrmPrimary::check_gpu(&gpu, &name)?;
            ensure!(has(khr::swapchain::NAME), "{name} missing VK_KHR_swapchain");
            // HAL picks the last match. Refuse ambiguous ICDs before acquisition.
            ensure!(
                matched.is_none(),
                "multiple Vulkan devices match the DRM primary"
            );
            matched = Some(device);
        }
    }
    matched.with_context(|| {
        format!(
            "no VK_EXT_physical_device_drm primary matches {}:{}",
            libc::major(dev),
            libc::minor(dev)
        )
    })
}

fn timing(mode: &vk::DisplayModePropertiesKHR) -> Timing {
    let p = mode.parameters;
    Timing {
        width: p.visible_region.width,
        height: p.visible_region.height,
        refresh_mhz: p.refresh_rate,
    }
}

// HAL 31 scans to the end even after a match. Duplicate timings can
// name distinct mode handles with different plane capabilities.
fn hal_mode(
    modes: &[vk::DisplayModePropertiesKHR],
    selected: Timing,
) -> Result<&vk::DisplayModePropertiesKHR> {
    modes
        .iter()
        .rfind(|m| timing(m) == selected)
        .context("selected Vulkan mode missing")
}

fn choose_plane(
    planes: &[vk::DisplayPlanePropertiesKHR],
    display: vk::DisplayKHR,
    reorder: bool,
    extent: vk::Extent2D,
    mut query: impl FnMut(u32) -> Result<vk::DisplayPlaneCapabilitiesKHR>,
) -> Result<u32> {
    let fits = |min: vk::Extent2D, max: vk::Extent2D| {
        (min.width..=max.width).contains(&extent.width)
            && (min.height..=max.height).contains(&extent.height)
    };
    let origin =
        |min: vk::Offset2D, max: vk::Offset2D| min.x <= 0 && min.y <= 0 && max.x >= 0 && max.y >= 0;
    let mut reasons = Vec::new();
    for (index, plane) in planes.iter().enumerate() {
        let index = index as u32;
        if plane.current_display != vk::DisplayKHR::null() && plane.current_display != display {
            reasons.push(format!("{index}: assigned to another display"));
            continue;
        }
        // HAL leaves planeStackIndex at zero.
        if plane.current_stack_index != 0 && !reorder {
            reasons.push(format!("{index}: fixed nonzero stack"));
            continue;
        }
        let caps = match query(index) {
            Ok(caps) => caps,
            Err(e) => {
                reasons.push(format!("{index}: {e:#}"));
                continue;
            }
        };
        if caps
            .supported_alpha
            .contains(vk::DisplayPlaneAlphaFlagsKHR::OPAQUE)
            && fits(caps.min_src_extent, caps.max_src_extent)
            && fits(caps.min_dst_extent, caps.max_dst_extent)
            && origin(caps.min_src_position, caps.max_src_position)
            && origin(caps.min_dst_position, caps.max_dst_position)
        {
            return Ok(index);
        }
        reasons.push(format!("{index}: cannot map opaque full mode at origin"));
    }
    bail!(
        "no compatible Vulkan plane for {extent:?} ({})",
        reasons.join(", ")
    )
}

struct Target {
    gpu: vk::PhysicalDevice,
    display: vk::DisplayKHR,
    plane: u32,
    snapshot: KmsDisplay,
    direct: ext::direct_mode_display::Instance,
}

fn preflight(
    instance: &wgpu::Instance,
    primary: &DrmPrimary,
    output: &DrmOutput,
    options: &KmsOptions,
) -> Result<Target> {
    // SAFETY: borrow wgpu's instance for queries only. The acquired display
    // guard retains this same instance through vkReleaseDisplayEXT.
    let hal = unsafe { instance.as_hal::<Vulkan>() }.context("wgpu Vulkan backend unavailable")?;
    let shared = hal.shared_instance();
    check_extensions(shared.extensions())?;
    ensure!(
        shared.instance_api_version() >= vk::API_VERSION_1_1,
        "wgpu DRM requires Vulkan 1.1"
    );
    let vk = shared.raw_instance();
    let fd = output.card.as_fd();
    let gpu = physical_device(vk, primary)?;
    let drm = ext::acquire_drm_display::Instance::new(shared.entry(), vk);
    let direct = ext::direct_mode_display::Instance::new(shared.entry(), vk);
    let khr = khr::display::Instance::new(shared.entry(), vk);
    // SAFETY: the active seat owns the matched primary node and connector.
    let display =
        unsafe { drm.get_drm_display(gpu, fd.as_raw_fd(), output.connector.handle().into()) }
            .context("vkGetDrmDisplayEXT")?;
    ensure!(
        display != vk::DisplayKHR::null(),
        "vkGetDrmDisplayEXT returned null"
    );

    // SAFETY: the GPU and display belong to this live instance with KHR_display.
    let (properties, modes, planes) = unsafe {
        (
            khr.get_physical_device_display_properties(gpu)
                .context("vkGetPhysicalDeviceDisplayPropertiesKHR")?,
            khr.get_display_mode_properties(gpu, display)
                .context("vkGetDisplayModePropertiesKHR")?,
            khr.get_physical_device_display_plane_properties(gpu)
                .context("vkGetPhysicalDeviceDisplayPlanePropertiesKHR")?,
        )
    };
    let props = properties
        .iter()
        .find(|p| p.display == display)
        .context("Vulkan display absent from inventory")?;
    ensure!(
        props
            .supported_transforms
            .contains(vk::SurfaceTransformFlagsKHR::IDENTITY),
        "Vulkan display lacks IDENTITY transform"
    );
    let timings: Vec<_> = modes.iter().map(timing).collect();
    let (snapshot, _) = output.select(&timings, options.mode, options.scale)?;
    let mode = hal_mode(&modes, snapshot.timing)?;
    let plane = choose_plane(
        &planes,
        display,
        props.plane_reorder_possible == vk::TRUE,
        mode.parameters.visible_region,
        |index| {
            // SAFETY: index is in range and we check support before querying this mode.
            unsafe {
                let supported = khr
                    .get_display_plane_supported_displays(gpu, index)
                    .context("vkGetDisplayPlaneSupportedDisplaysKHR")?;
                ensure!(supported.contains(&display), "unsupported display");
                khr.get_display_plane_capabilities(gpu, mode.display_mode, index)
                    .context("vkGetDisplayPlaneCapabilitiesKHR")
            }
        },
    )?;
    Ok(Target {
        gpu,
        display,
        plane,
        snapshot,
        direct,
    })
}

// HAL forwards this number unchanged. Mesa 25.0.7 stores it on acquire
// and closes it in wsi_ReleaseDisplayEXT. A borrowing driver may still
// use it until instance destruction. GPUI's sprite atlas can retain the
// device and queue past DisplayLease. We cannot observe that final drop
// or safely reclaim a possibly recycled descriptor.
//
// Hand off one CLOEXEC duplicate per surface attempt, even if HAL fails
// partway through acquisition. The standalone launch makes one attempt,
// with no retries on redraw or VT resume. If the driver leaves it open,
// process exit closes it. The original always stays with the seat.
fn driver_fd(seat: BorrowedFd<'_>) -> Result<RawFd> {
    Ok(seat
        .try_clone_to_owned()
        .context("duplicate seat fd for Vulkan")?
        .into_raw_fd())
}

struct DisplayLease {
    control: Rc<LoopControl>,
    instance: wgpu::Instance,
    acquired: Option<(
        ext::direct_mode_display::Instance,
        vk::PhysicalDevice,
        vk::DisplayKHR,
    )>,
    output: DrmOutput,
}

impl Drop for DisplayLease {
    fn drop(&mut self) {
        if let Some((direct, gpu, display)) = self.acquired.take() {
            // SAFETY: successful HAL creation acquired this display. Renderer
            // and surface drop first. HAL 31 does not release the display.
            let result = unsafe { (direct.fp().release_display_ext)(gpu, display) };
            if result != vk::Result::SUCCESS {
                self.control
                    .fail(anyhow!("vkReleaseDisplayEXT: {result:?}"));
            } else {
                log::info!("stage=vulkan_display_released");
            }
        }
        // HAL may fail on either side of acquisition. Never explicitly
        // release an unconfirmed display. Field order drops our instance
        // reference before the seat on every path.
        log::info!("stage=closing_seat_device");
    }
}

/// Field order is significant even when launch never opens a window.
pub(crate) struct RenderTarget {
    renderer: RefCell<WgpuRenderer>,
    lease: DisplayLease,
    pub display: Rc<KmsDisplay>,
}

pub(crate) struct DrawResult {
    pub presented: bool,
    pub redraw: bool,
}

impl RenderTarget {
    pub fn output(&self) -> &DrmOutput {
        &self.lease.output
    }

    pub fn renderer(&self) -> Ref<'_, WgpuRenderer> {
        self.renderer.borrow()
    }

    pub fn draw(&self, scene: &Scene) -> Result<DrawResult> {
        let mut renderer = self.renderer.borrow_mut();
        driver_call("KMS draw", || {
            ensure!(!renderer.device_lost(), "GPU lost before draw");
            let presented = renderer.draw(scene);
            let redraw = renderer.needs_redraw();
            ensure!(!renderer.device_lost(), "GPU lost during draw");
            Ok(DrawResult { presented, redraw })
        })
    }
}

pub(crate) fn prepare(
    output: DrmOutput,
    options: &KmsOptions,
    control: Rc<LoopControl>,
) -> Result<RenderTarget> {
    let context = format!(
        "Vulkan direct display {} {} {:?}",
        output.path.display(),
        output.connector,
        options.mode
    );
    driver_call(&context, || {
        output.session.check_active()?;
        check_master(output.card.as_fd())?;
        output.startup.mark("drm_master_verified");
        let primary = DrmPrimary::from_seat(output.card.as_fd())?;
        let instance = wgpu::Instance::new(DrmPrimary::instance_descriptor());
        output.startup.mark("vulkan_instance");
        let target = preflight(&instance, &primary, &output, options)?;
        output.startup.mark("vulkan_preflight");
        output.session.check_active()?;
        check_master(output.card.as_fd())?;
        let mut lease = DisplayLease {
            control,
            instance,
            acquired: None,
            output,
        };
        let instance = &lease.instance;
        let Timing {
            width,
            height,
            refresh_mhz,
        } = target.snapshot.timing;
        log::info!(
            "stage=acquire_drm_display mode={width}x{height}@{refresh_mhz}mHz vk_plane={}",
            target.plane
        );
        // SAFETY: all values came from the same matched GPU and connector on
        // this instance. The duplicate is reserved for the driver. RenderTarget
        // drops the renderer (including Surface<'static>) before DisplayLease,
        // which retains the seat fd and session until after Vulkan release.
        let surface = unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::Drm {
                fd: driver_fd(lease.output.card.as_fd())?,
                plane: target.plane,
                connector_id: lease.output.connector.handle().into(),
                width,
                height,
                refresh_rate: refresh_mhz,
            })
        }
        .context("wgpu create DRM surface")?;
        lease.acquired = Some((target.direct, target.gpu, target.display));
        lease.output.startup.mark("drm_surface");
        let context = GpuContext::default();
        let config = WgpuSurfaceConfig {
            size: size(
                DevicePixels(width.try_into()?),
                DevicePixels(height.try_into()?),
            ),
            transparent: false,
            preferred_present_mode: Some(wgpu::PresentMode::Fifo),
        };
        log::info!("stage=gpui_renderer present_mode=FIFO desired_maximum_frame_latency=2");
        let mut renderer = WgpuRenderer::new_with_surface(
            context.clone(),
            instance.clone(),
            surface,
            config,
            None,
        )
        .context("GPUI adapter, device and pipelines")?;
        let ctx = context.borrow();
        let ctx = ctx.as_ref().context("renderer has no GPU context")?;
        // SAFETY: read identity only while the context and instance live.
        let adapter = unsafe { ctx.adapter.as_hal::<Vulkan>() }
            .context("renderer selected a non-Vulkan adapter")?;
        ensure!(
            adapter.raw_physical_device() == target.gpu,
            "renderer selected a different Vulkan GPU"
        );
        trace_first_touch(&ctx.device);
        ensure!(
            width.max(height) <= ctx.device.limits().max_texture_dimension_2d,
            "device would clamp surface size"
        );
        ensure!(!renderer.device_lost(), "GPU lost during renderer setup");
        if let Some(bgr) = target.snapshot.bgr {
            renderer.set_subpixel_layout(bgr);
        }
        lease.output.startup.mark("adapter_device_pipelines_ready");
        lease.output.session.check_active()?;
        check_master(lease.output.card.as_fd())?;
        Ok(RenderTarget {
            renderer: renderer.into(),
            lease,
            display: Rc::new(target.snapshot),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ash::vk::Handle;
    use std::{
        io::{ErrorKind, Read},
        os::{
            fd::{FromRawFd, OwnedFd},
            unix::net::UnixStream,
        },
    };

    #[test]
    fn refuses_non_drm_fds_and_missing_display_extensions() {
        let (fd, _) = UnixStream::pair().unwrap();
        assert!(check_master(fd.as_fd()).is_err());
        let extensions = [
            khr::surface::NAME,
            khr::display::NAME,
            ext::direct_mode_display::NAME,
            ext::acquire_drm_display::NAME,
        ];
        check_extensions(&extensions).unwrap();
        for missing in extensions {
            let mut enabled = extensions.to_vec();
            enabled.retain(|&name| name != missing);
            let error = check_extensions(&enabled).unwrap_err();
            assert!(error.to_string().contains(missing.to_str().unwrap()));
        }
    }

    #[test]
    fn first_touch_trace_is_opt_in_and_reports_display_timing() {
        assert!(!first_touch_trace_enabled(None));
        for value in ["", "0", "true", "01", " 1", "1 "] {
            assert!(
                !first_touch_trace_enabled(Some(OsStr::new(value))),
                "{value:?}"
            );
        }
        assert!(first_touch_trace_enabled(Some(OsStr::new("1"))));
        let enabled = [khr::swapchain::NAME, ash::google::display_timing::NAME];
        assert!(display_timing_enabled(&enabled));
        assert!(!display_timing_enabled(&enabled[..1]));
        assert!(!display_timing_enabled(&[]));
    }

    #[test]
    fn vulkan_uses_default_adapter_requirements() {
        let descriptor = DrmPrimary::instance_descriptor();
        assert_eq!(descriptor.backends, wgpu::Backends::VULKAN);
        assert!(
            !descriptor
                .flags
                .contains(wgpu::InstanceFlags::ALLOW_UNDERLYING_NONCOMPLIANT_ADAPTER)
        );
    }

    #[test]
    fn requires_a_hardware_device() {
        let gpu = vk::PhysicalDeviceProperties::default();
        for kind in [
            vk::PhysicalDeviceType::INTEGRATED_GPU,
            vk::PhysicalDeviceType::DISCRETE_GPU,
        ] {
            DrmPrimary::check_gpu(&gpu.device_type(kind), "hardware").unwrap();
        }
        let cpu = gpu.device_type(vk::PhysicalDeviceType::CPU);
        assert!(DrmPrimary::check_gpu(&cpu, "software").is_err());
    }

    #[test]
    fn only_an_advertised_matching_primary_node_is_accepted() {
        let dev = libc::makedev(226, 1);
        let mut props = vk::PhysicalDeviceDrmPropertiesEXT::default()
            .has_render(true)
            .render_major(226)
            .render_minor(1)
            .primary_major(226)
            .primary_minor(1);
        assert!(matches_drm(&props, dev, true).is_err());
        props.has_primary = vk::TRUE;
        assert!(matches_drm(&props, dev, false).is_err());
        assert!(matches_drm(&props, dev, true).unwrap());
        assert!(!matches_drm(&props, libc::makedev(226, 0), true).unwrap());
        assert!(!matches_drm(&props, libc::makedev(1, 1), false).unwrap());
    }

    #[test]
    fn reject_a_later_hal_render_match_even_with_unset_flags() {
        let dev = libc::makedev(226, 1);
        let primary = vk::PhysicalDeviceDrmPropertiesEXT::default()
            .has_primary(true)
            .primary_major(226)
            .primary_minor(1);
        let later = primary.primary_minor(2).render_major(226).render_minor(1);
        assert!(matches_drm(&primary, dev, true).unwrap());
        assert!(matches_drm(&later.has_render(true), dev, true).is_err());
        assert!(matches_drm(&later, dev, true).is_err());
        assert!(matches_drm(&later, dev, false).is_err());
    }

    #[test]
    fn duplicate_timings_use_the_same_handle_as_hal_without_rounding() {
        let mode = |id, refresh| {
            vk::DisplayModePropertiesKHR::default()
                .display_mode(vk::DisplayModeKHR::from_raw(id))
                .parameters(
                    vk::DisplayModeParametersKHR::default()
                        .visible_region(vk::Extent2D {
                            width: 1920,
                            height: 1080,
                        })
                        .refresh_rate(refresh),
                )
        };
        let modes = [mode(1, 60053), mode(2, 60053), mode(3, 60000)];
        let selected = timing(&modes[0]);
        assert_eq!(selected.refresh_mhz, 60053);
        assert_eq!(
            hal_mode(&modes, selected).unwrap().display_mode,
            modes[1].display_mode
        );
        assert!(hal_mode(&modes[2..], selected).is_err());
    }

    #[test]
    fn plane_index_must_match_hal_stack_alpha_and_full_mode() {
        let selected = vk::DisplayKHR::from_raw(7);
        let extent = vk::Extent2D {
            width: 1280,
            height: 720,
        };
        let caps = vk::DisplayPlaneCapabilitiesKHR::default()
            .supported_alpha(vk::DisplayPlaneAlphaFlagsKHR::OPAQUE)
            .max_src_extent(extent)
            .max_dst_extent(extent);
        let mut planes = [vk::DisplayPlanePropertiesKHR::default(); 7];
        planes[0].current_display = vk::DisplayKHR::from_raw(9);
        planes[1].current_stack_index = 1;
        let query = |index| match index {
            0 | 1 => panic!("must not query occupied or fixed planes"),
            2 => bail!("not supported"),
            3 => Ok(caps.supported_alpha(vk::DisplayPlaneAlphaFlagsKHR::GLOBAL)),
            4 => Ok(caps.max_src_extent(extent.width(1279))),
            5 => Ok(caps.min_dst_position(vk::Offset2D { x: 1, y: 0 })),
            _ => Ok(caps),
        };
        assert_eq!(
            choose_plane(&planes, selected, false, extent, query).unwrap(),
            6
        );
        assert!(choose_plane(&planes[..6], selected, false, extent, query).is_err());
        assert_eq!(
            choose_plane(&planes, selected, true, extent, |_| Ok(caps)).unwrap(),
            1
        );
    }

    #[test]
    fn driver_gets_a_cloexec_duplicate_independent_of_the_seat_fd() {
        let (seat, mut peer) = UnixStream::pair().unwrap();
        let raw = driver_fd(seat.as_fd()).unwrap();
        assert_ne!(raw, seat.as_raw_fd());
        // SAFETY: this test stands in for the driver and owns the handoff.
        let driver = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: F_GETFD only queries the live descriptor's flags.
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
        drop(driver);
        assert!(seat.try_clone().is_ok());
        drop(seat);
        peer.set_nonblocking(true).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn unwinding_releases_the_seat_but_leaves_the_driver_duplicate_live() {
        let (local, mut peer) = UnixStream::pair().unwrap();
        let mut driver = None;
        let error = driver_call::<()>("surface", || {
            let seat = local;
            let raw = driver_fd(seat.as_fd())?;
            // SAFETY: simulate a driver retaining its fd across a HAL panic.
            driver = Some(unsafe { OwnedFd::from_raw_fd(raw) });
            panic!("acquisition failed");
        })
        .unwrap_err();
        let detail = format!("{error:#}");
        assert!(detail.contains("surface") && detail.contains("acquisition failed"));
        peer.set_nonblocking(true).unwrap();
        assert_eq!(
            peer.read(&mut [0]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        drop(driver);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
}
