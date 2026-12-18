//! Vulkan direct-to-display support: the checks wgpu's `SurfaceTargetUnsafe::Drm` path
//! depends on, done with plain ash so that failures are reported instead of panicking
//! (wgpu-hal 31 `expect`s on several of them).

use std::{
    ffi::{CStr, c_char},
    os::fd::{AsFd, AsRawFd, IntoRawFd},
    time::{Duration, Instant},
};

use ash::{ext, khr, vk};

use crate::{
    drm_probe::Card,
    report::{
        AcquireReport, DisplayExtensions, DrmDevice, PhysicalDevice, PresentReport, SurfaceReport,
        SwapchainReport, VulkanDisplay, VulkanMode, VulkanReport,
    },
};

pub struct VkProbe {
    _entry: ash::Entry,
    properties2: bool,
    instance: ash::Instance,
    /// Present only when all three display extensions were enabled.
    display: Option<DisplayFns>,
    surface: khr::surface::Instance,
    devices: Vec<vk::PhysicalDevice>,
}

pub struct DisplayTarget<'a> {
    fns: &'a DisplayFns,
    device: vk::PhysicalDevice,
    display: vk::DisplayKHR,
    modes: Vec<vk::DisplayModePropertiesKHR>,
    planes: Vec<vk::DisplayPlanePropertiesKHR>,
}

fn timing(mode: &vk::DisplayModePropertiesKHR) -> VulkanMode {
    VulkanMode {
        width: mode.parameters.visible_region.width,
        height: mode.parameters.visible_region.height,
        refresh_mhz: mode.parameters.refresh_rate,
    }
}

struct DisplayFns {
    display: khr::display::Instance,
    drm: ext::acquire_drm_display::Instance,
    direct: ext::direct_mode_display::Instance,
}

impl DisplayTarget<'_> {
    pub fn choose_plane(&self, mode_index: usize, indices: &[u32]) -> Result<u32, String> {
        let mode = &self.modes[mode_index];
        choose_plane(indices, mode.parameters.visible_region, |index| {
            let plane = self.planes[index as usize];
            if plane.current_display != vk::DisplayKHR::null()
                && plane.current_display != self.display
            {
                return Err("in use by another display".into());
            }
            // SAFETY: both handles and the supporting plane are from this inventory.
            unsafe {
                self.fns.display.get_display_plane_capabilities(
                    self.device,
                    mode.display_mode,
                    index,
                )
            }
            .map_err(|e| format!("vkGetDisplayPlaneCapabilitiesKHR: {e}"))
        })
    }
}

fn fits(extent: vk::Extent2D, min: vk::Extent2D, max: vk::Extent2D) -> bool {
    (min.width..=max.width).contains(&extent.width)
        && (min.height..=max.height).contains(&extent.height)
}

fn choose_plane(
    indices: &[u32],
    extent: vk::Extent2D,
    mut query: impl FnMut(u32) -> Result<vk::DisplayPlaneCapabilitiesKHR, String>,
) -> Result<u32, String> {
    let mut failures = Vec::new();
    for &index in indices {
        let caps = match query(index) {
            Ok(caps) => caps,
            Err(error) => {
                failures.push(format!("plane {index}: {error}"));
                continue;
            }
        };
        let origin = |min: vk::Offset2D, max: vk::Offset2D| {
            min.x <= 0 && min.y <= 0 && max.x >= 0 && max.y >= 0
        };
        // wgpu-hal 31 creates an opaque, full-mode display surface.
        if !caps
            .supported_alpha
            .contains(vk::DisplayPlaneAlphaFlagsKHR::OPAQUE)
        {
            failures.push(format!(
                "plane {index}: no OPAQUE alpha ({:?})",
                caps.supported_alpha
            ));
        } else if !fits(extent, caps.min_src_extent, caps.max_src_extent)
            || !fits(extent, caps.min_dst_extent, caps.max_dst_extent)
            || !origin(caps.min_src_position, caps.max_src_position)
            || !origin(caps.min_dst_position, caps.max_dst_position)
        {
            failures.push(format!(
                "plane {index}: cannot map {}x{} at origin",
                extent.width, extent.height
            ));
        } else {
            return Ok(index);
        }
    }
    Err(format!(
        "no compatible Vulkan plane for this mode ({})",
        failures.join(", ")
    ))
}

fn surface_parameters(
    info: &vk::DisplaySurfaceCreateInfoKHR<'_>,
    modes: &[vk::DisplayModePropertiesKHR],
    selected_mode: usize,
    selected_plane: u32,
) -> Result<SurfaceReport, String> {
    let mode_index = modes
        .iter()
        .position(|mode| mode.display_mode == info.display_mode)
        .ok_or("surface mode handle absent from display inventory")?;
    let mode = timing(&modes[mode_index]);
    let extent = (info.image_extent.width, info.image_extent.height);
    if mode_index != selected_mode
        || info.plane_index != selected_plane
        || extent != (mode.width, mode.height)
    {
        return Err(format!(
            "surface mode {mode_index}, plane {}, extent {}x{} differs from selected mode {selected_mode}, plane {selected_plane}, visible region {:?}",
            info.plane_index, extent.0, extent.1, modes[selected_mode].parameters.visible_region
        ));
    }
    Ok(SurfaceReport {
        mode_index,
        mode,
        plane_index: info.plane_index,
        plane_stack_index: info.plane_stack_index,
        extent,
        transform: format!("{:?}", info.transform),
        alpha_mode: format!("{:?}", info.alpha_mode),
        global_alpha: info.global_alpha,
    })
}

fn swapchain_parameters(
    surface: vk::SurfaceKHR,
    visible: vk::Extent2D,
    caps: &vk::SurfaceCapabilitiesKHR,
    format: vk::SurfaceFormatKHR,
) -> Result<vk::SwapchainCreateInfoKHR<'static>, String> {
    let extent = match caps.current_extent {
        vk::Extent2D {
            width: u32::MAX,
            height: u32::MAX,
        } => visible,
        fixed => fixed,
    };
    if extent != visible || !fits(extent, caps.min_image_extent, caps.max_image_extent) {
        return Err(format!(
            "incompatible swapchain extent {}x{} for selected visible region {}x{} (allowed {}x{}..{}x{})",
            extent.width,
            extent.height,
            visible.width,
            visible.height,
            caps.min_image_extent.width,
            caps.min_image_extent.height,
            caps.max_image_extent.width,
            caps.max_image_extent.height
        ));
    }
    let identity = vk::SurfaceTransformFlagsKHR::IDENTITY;
    if caps.current_transform != identity || !caps.supported_transforms.contains(identity) {
        return Err(format!(
            "unsupported orientation: IDENTITY required (current {:?}, supported {:?})",
            caps.current_transform, caps.supported_transforms
        ));
    }
    let mut image_count = caps.min_image_count.max(2);
    if caps.max_image_count > 0 {
        image_count = image_count.min(caps.max_image_count);
    }
    let alpha = [
        vk::CompositeAlphaFlagsKHR::OPAQUE,
        vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED,
        vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED,
        vk::CompositeAlphaFlagsKHR::INHERIT,
    ]
    .into_iter()
    .find(|flag| caps.supported_composite_alpha.contains(*flag))
    .ok_or("no supported swapchain composite alpha")?;
    Ok(vk::SwapchainCreateInfoKHR::default()
        .surface(surface)
        .min_image_count(image_count)
        .image_format(format.format)
        .image_color_space(format.color_space)
        .image_extent(extent)
        .image_array_layers(1)
        .image_usage(vk::ImageUsageFlags::TRANSFER_DST)
        .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
        .pre_transform(identity)
        .composite_alpha(alpha)
        .present_mode(vk::PresentModeKHR::FIFO)
        .clipped(true))
}

impl From<&vk::SwapchainCreateInfoKHR<'_>> for SwapchainReport {
    fn from(info: &vk::SwapchainCreateInfoKHR<'_>) -> Self {
        Self {
            format: format!("{:?}", info.image_format),
            color_space: format!("{:?}", info.image_color_space),
            extent: (info.image_extent.width, info.image_extent.height),
            min_image_count: info.min_image_count,
            image_count: None,
            present_mode: format!("{:?}", info.present_mode),
            composite_alpha: format!("{:?}", info.composite_alpha),
            pre_transform: format!("{:?}", info.pre_transform),
        }
    }
}

impl Drop for VkProbe {
    fn drop(&mut self) {
        // SAFETY: every object created from this instance has been destroyed by the
        // functions that created it; nothing else holds the instance.
        unsafe { self.instance.destroy_instance(None) };
    }
}

fn version_string(version: u32) -> String {
    format!(
        "{}.{}.{}",
        vk::api_version_major(version),
        vk::api_version_minor(version),
        vk::api_version_patch(version)
    )
}

fn c_str(bytes: &[c_char]) -> String {
    let bytes: Vec<u8> = bytes.iter().map(|&c| c as u8).collect();
    CStr::from_bytes_until_nul(&bytes)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl VkProbe {
    /// Loads Vulkan and creates an instance with the display extensions, recording what
    /// happened in `report`. Returns `None` when there is no usable instance.
    pub fn new(report: &mut VulkanReport) -> Option<Self> {
        // SAFETY: loading the system Vulkan loader runs its initialisers; this is the
        // documented way to use ash with a dynamically loaded loader.
        let entry = match unsafe { ash::Entry::load() } {
            Ok(entry) => entry,
            Err(error) => {
                report.load_error = Some(error.to_string());
                return None;
            }
        };
        // SAFETY: `entry` holds a loaded loader.
        let loader_version = unsafe { entry.try_enumerate_instance_version() }
            .map_err(|e| report.instance_error = Some(format!("vkEnumerateInstanceVersion: {e}")))
            .ok()?
            .unwrap_or(vk::API_VERSION_1_0);
        report.loader_version = Some(version_string(loader_version));

        // SAFETY: `entry` holds a loaded loader; no layer name is passed.
        let available = unsafe { entry.enumerate_instance_extension_properties(None) }
            .map_err(|e| {
                report.instance_error = Some(format!("vkEnumerateInstanceExtensionProperties: {e}"))
            })
            .ok()?;
        let has = |name: &CStr| {
            available
                .iter()
                .any(|ext| ext.extension_name_as_c_str() == Ok(name))
        };
        let supported = DisplayExtensions {
            khr_surface: has(khr::surface::NAME),
            khr_display: has(khr::display::NAME),
            ext_direct_mode_display: has(ext::direct_mode_display::NAME),
            ext_acquire_drm_display: has(ext::acquire_drm_display::NAME),
        };
        let display_supported = supported.all();
        report.instance_extensions = Some(supported);

        let api_version = if loader_version >= vk::API_VERSION_1_1 {
            vk::API_VERSION_1_1
        } else {
            vk::API_VERSION_1_0
        };
        let mut extensions: Vec<*const c_char> = Vec::new();
        if has(khr::surface::NAME) {
            extensions.push(khr::surface::NAME.as_ptr());
        }
        if display_supported {
            extensions.push(khr::display::NAME.as_ptr());
            extensions.push(ext::direct_mode_display::NAME.as_ptr());
            extensions.push(ext::acquire_drm_display::NAME.as_ptr());
        }
        let app = vk::ApplicationInfo::default()
            .application_name(c"gpui-kms-probe")
            .api_version(api_version);
        let create_info = vk::InstanceCreateInfo::default()
            .application_info(&app)
            .enabled_extension_names(&extensions);
        // SAFETY: `create_info` and everything it points to outlive the call, and every
        // enabled extension was reported as available by the loader.
        let instance = match unsafe { entry.create_instance(&create_info, None) } {
            Ok(instance) => instance,
            Err(error) => {
                report.instance_error = Some(format!("vkCreateInstance: {error}"));
                return None;
            }
        };
        // SAFETY: `instance` is a valid instance.
        let devices = unsafe { instance.enumerate_physical_devices() }.unwrap_or_else(|e| {
            report.instance_error = Some(format!("vkEnumeratePhysicalDevices: {e}"));
            Vec::new()
        });
        let display = display_supported.then(|| DisplayFns {
            display: khr::display::Instance::new(&entry, &instance),
            drm: ext::acquire_drm_display::Instance::new(&entry, &instance),
            direct: ext::direct_mode_display::Instance::new(&entry, &instance),
        });
        let surface = khr::surface::Instance::new(&entry, &instance);
        Some(Self {
            _entry: entry,
            properties2: api_version >= vk::API_VERSION_1_1,
            instance,
            display,
            surface,
            devices,
        })
    }

    /// Describes each physical device and matches it to a DRM device by device number.
    pub fn physical_devices(&self, drm_devices: &[DrmDevice]) -> Vec<PhysicalDevice> {
        self.devices
            .iter()
            .enumerate()
            .map(|(index, &device)| self.describe(index, device, drm_devices))
            .collect()
    }

    fn describe(
        &self,
        index: usize,
        device: vk::PhysicalDevice,
        drm_devices: &[DrmDevice],
    ) -> PhysicalDevice {
        // SAFETY: `device` was enumerated from `self.instance`.
        let props = unsafe { self.instance.get_physical_device_properties(device) };
        // SAFETY: as above.
        let extensions = unsafe { self.instance.enumerate_device_extension_properties(device) };
        let has = |name: &CStr| {
            extensions.as_ref().ok().map(|list| {
                list.iter()
                    .any(|ext| ext.extension_name_as_c_str() == Ok(name))
            })
        };
        let mut report = PhysicalDevice {
            index,
            name: props
                .device_name_as_c_str()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            kind: format!("{:?}", props.device_type),
            api_version: version_string(props.api_version),
            driver_version: props.driver_version,
            vendor_id: props.vendor_id,
            device_id: props.device_id,
            extension_error: extensions
                .as_ref()
                .err()
                .map(|e| format!("vkEnumerateDeviceExtensionProperties: {e}")),
            external_memory_dma_buf: has(ext::external_memory_dma_buf::NAME),
            external_memory_fd: has(khr::external_memory_fd::NAME),
            image_drm_format_modifier: has(ext::image_drm_format_modifier::NAME),
            swapchain: has(khr::swapchain::NAME),
            physical_device_drm: has(ext::physical_device_drm::NAME),
            ..Default::default()
        };

        let has_drm = self.properties2 && has(ext::physical_device_drm::NAME) == Some(true);
        let has_driver = self.properties2
            && (props.api_version >= vk::API_VERSION_1_2
                || has(khr::driver_properties::NAME) == Some(true));
        let mut drm_props = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut driver_props = vk::PhysicalDeviceDriverProperties::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default();
        if has_drm {
            props2 = props2.push_next(&mut drm_props);
        }
        if has_driver {
            props2 = props2.push_next(&mut driver_props);
        }
        if has_drm || has_driver {
            // SAFETY: `device` is valid and the chained structs are only those whose
            // extensions (or core version) the device reports.
            unsafe {
                self.instance
                    .get_physical_device_properties2(device, &mut props2)
            };
        }
        if has_driver {
            report.driver = Some(c_str(&driver_props.driver_name));
            report.driver_info = Some(c_str(&driver_props.driver_info));
        }
        if has_drm {
            let primary = (drm_props.has_primary == vk::TRUE)
                .then_some((drm_props.primary_major, drm_props.primary_minor));
            let render = (drm_props.has_render == vk::TRUE)
                .then_some((drm_props.render_major, drm_props.render_minor));
            report.drm_primary = primary;
            report.drm_render = render;
            let devs: Vec<u64> = [primary, render]
                .into_iter()
                .flatten()
                .map(|(major, minor)| libc::makedev(major as u32, minor as u32))
                .collect();
            report.drm_device = drm_devices
                .iter()
                .find(|drm| drm.dev != 0 && devs.contains(&drm.dev))
                .map(|drm| drm.path.clone());
        }
        report
    }

    /// Inventory the selected output. Retain handles in the same order as the report.
    pub fn display_for_connector(
        &self,
        device_index: usize,
        card: &Card,
        connector_id: u32,
        report: &mut VulkanDisplay,
    ) -> Result<DisplayTarget<'_>, String> {
        report.physical_device = device_index;
        let fns = self
            .display
            .as_ref()
            .ok_or("display extensions are not enabled")?;
        let device = self.devices[device_index];
        let fd = card.as_fd().as_raw_fd();

        // SAFETY: device is from this instance and the DRM primary node stays open.
        let display = unsafe { fns.drm.get_drm_display(device, fd, connector_id) }
            .map_err(|e| format!("vkGetDrmDisplayEXT: {e}"))?;
        if display == vk::DisplayKHR::null() {
            return Err("vkGetDrmDisplayEXT returned no display".into());
        }

        // SAFETY: device and display belong to this instance with VK_KHR_display enabled.
        let displays = unsafe { fns.display.get_physical_device_display_properties(device) }
            .map_err(|e| format!("vkGetPhysicalDeviceDisplayPropertiesKHR: {e}"))?;
        if let Some(props) = displays.iter().find(|props| props.display == display) {
            // SAFETY: the driver returns either null or a NUL-terminated display name.
            report.name = unsafe { props.display_name_as_c_str() }
                .map(|name| name.to_string_lossy().into_owned());
            let mm = props.physical_dimensions;
            report.physical_dimensions_mm =
                (mm.width > 0 && mm.height > 0).then_some((mm.width, mm.height));
            report.physical_resolution = Some((
                props.physical_resolution.width,
                props.physical_resolution.height,
            ));
            report.supported_transforms = Some(transform_names(props.supported_transforms));
        }

        // SAFETY: display was returned for device by this instance.
        let modes = unsafe { fns.display.get_display_mode_properties(device, display) }
            .map_err(|e| format!("vkGetDisplayModePropertiesKHR: {e}"))?;
        report.modes = modes.iter().map(timing).collect();
        // SAFETY: device belongs to this instance.
        let planes = unsafe {
            fns.display
                .get_physical_device_display_plane_properties(device)
        }
        .map_err(|e| format!("vkGetPhysicalDeviceDisplayPlanePropertiesKHR: {e}"))?;
        for index in 0..planes.len() as u32 {
            // SAFETY: index is below the plane count the driver just reported.
            let supported = unsafe {
                fns.display
                    .get_display_plane_supported_displays(device, index)
            }
            .map_err(|e| format!("vkGetDisplayPlaneSupportedDisplaysKHR({index}): {e}"))?;
            if supported.contains(&display) {
                report.plane_indices.push(index);
            }
        }
        Ok(DisplayTarget {
            fns,
            device,
            display,
            modes,
            planes,
        })
    }

    pub fn acquire(
        &self,
        card: &Card,
        target: &DisplayTarget<'_>,
        mode_index: usize,
        plane_index: u32,
        present_seconds: Option<f64>,
    ) -> AcquireReport {
        let start = Instant::now();
        let DisplayTarget {
            fns,
            device,
            display,
            ref modes,
            ref planes,
        } = *target;
        let mode = &modes[mode_index];
        let mut report = AcquireReport::default();
        // Mesa 25.0 stores this descriptor and closes it in vkReleaseDisplayEXT.
        // Keep Rust's Card owner independent of the driver's lifetime.
        let display_fd = match card.as_fd().try_clone_to_owned() {
            Ok(fd) => fd,
            Err(error) => {
                report.error = Some(format!("duplicate display fd: {error}"));
                report.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                return report;
            }
        };

        // vkAcquireDrmDisplayEXT needs the fd to be DRM master; `probe_card` took it when
        // it could and kept it.
        // SAFETY: `display` belongs to `device`, and `card` is the DRM fd it was looked up on.
        if let Err(error) = unsafe {
            fns.drm
                .acquire_drm_display(device, display_fd.as_raw_fd(), display)
        } {
            report.error = Some(format!(
                "vkAcquireDrmDisplayEXT: {error} (another process may be DRM master, or the \
                 driver already holds the display through its own fd)"
            ));
            report.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            return report;
        }

        // Other drivers may only borrow the fd. In this single-shot probe let
        // process exit reclaim it in that case, avoiding a possible double close.
        let _ = display_fd.into_raw_fd();
        report.acquired = true;

        // All post-acquisition errors flow through release below.
        let create_info = vk::DisplaySurfaceCreateInfoKHR::default()
            .display_mode(mode.display_mode)
            .plane_index(plane_index)
            .plane_stack_index(planes[plane_index as usize].current_stack_index)
            .transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
            .global_alpha(1.0)
            .alpha_mode(vk::DisplayPlaneAlphaFlagsKHR::OPAQUE)
            .image_extent(mode.parameters.visible_region);
        let result = surface_parameters(&create_info, modes, mode_index, plane_index).and_then(
            |parameters| {
                // SAFETY: the acquired display supports this mode and plane, checked in preflight.
                let surface =
                    unsafe { fns.display.create_display_plane_surface(&create_info, None) }
                        .map_err(|e| format!("vkCreateDisplayPlaneSurfaceKHR: {e}"))?;
                report.surface = Some(parameters);
                Ok(surface)
            },
        );
        match result {
            Ok(surface) => {
                self.describe_surface(device, surface, &mut report);
                report.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                if let Some(seconds) = present_seconds {
                    eprintln!("present: setting up FIFO colour cycle for {seconds} s");
                    let mut present = PresentReport::default();
                    let started = Instant::now();
                    // SAFETY: surface stays alive through swapchain teardown.
                    let result = unsafe {
                        self.present_test(
                            device,
                            surface,
                            mode.parameters.visible_region,
                            seconds,
                            &mut present,
                        )
                    };
                    present.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    present.error = result.err();
                    report.present = Some(present);
                }
                // SAFETY: the present test destroyed its swapchain before returning.
                unsafe { self.surface.destroy_surface(surface, None) };
            }
            Err(error) => {
                report.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                report.error = Some(error);
            }
        }
        // SAFETY: the display was acquired above and the surface is gone.
        let result = unsafe { (fns.direct.fp().release_display_ext)(device, display) };
        if result != vk::Result::SUCCESS {
            report.release_error = Some(format!("vkReleaseDisplayEXT: {result}"));
        }
        report
    }

    fn describe_surface(
        &self,
        device: vk::PhysicalDevice,
        surface: vk::SurfaceKHR,
        report: &mut AcquireReport,
    ) {
        // SAFETY: `surface` was created on this instance for a display of `device`.
        unsafe {
            match self
                .surface
                .get_physical_device_surface_capabilities(device, surface)
            {
                Ok(caps) => {
                    report.min_image_count = Some(caps.min_image_count);
                    report.max_image_count = Some(caps.max_image_count);
                    report.supported_usage = Some(format!("{:?}", caps.supported_usage_flags));
                }
                Err(e) => report
                    .query_errors
                    .push(format!("vkGetPhysicalDeviceSurfaceCapabilitiesKHR: {e}")),
            }
            report.formats = self
                .surface
                .get_physical_device_surface_formats(device, surface)
                .map(|formats| {
                    formats
                        .iter()
                        .map(|f| format!("{:?}/{:?}", f.format, f.color_space))
                        .collect()
                })
                .map_err(|e| {
                    report
                        .query_errors
                        .push(format!("vkGetPhysicalDeviceSurfaceFormatsKHR: {e}"))
                })
                .ok();
            report.present_modes = self
                .surface
                .get_physical_device_surface_present_modes(device, surface)
                .map(|modes| modes.iter().map(|mode| format!("{mode:?}")).collect())
                .map_err(|e| {
                    report
                        .query_errors
                        .push(format!("vkGetPhysicalDeviceSurfacePresentModesKHR: {e}"))
                })
                .ok();
        }
    }

    /// Clears swapchain images to a cycling colour with FIFO presentation and records the
    /// acquisition intervals. These are not measured scanout times.
    ///
    /// # Safety
    /// `surface` must be a live display-plane surface on this instance for `device`.
    unsafe fn present_test(
        &self,
        device: vk::PhysicalDevice,
        surface: vk::SurfaceKHR,
        mode_extent: vk::Extent2D,
        seconds: f64,
        report: &mut PresentReport,
    ) -> Result<(), String> {
        let started = Instant::now();
        let instance = &self.instance;
        // SAFETY (whole function): every handle is created here from `instance`/`device`
        // and destroyed by `PresentContext::drop` after the device is idle.
        unsafe {
            let families = instance.get_physical_device_queue_family_properties(device);
            let mut family = None;
            for (i, props) in families.iter().enumerate() {
                if props.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    && self
                        .surface
                        .get_physical_device_surface_support(device, i as u32, surface)
                        .map_err(|e| format!("vkGetPhysicalDeviceSurfaceSupportKHR({i}): {e}"))?
                {
                    family = Some(i as u32);
                    break;
                }
            }
            let family = family.ok_or("no graphics queue family can present to the display")?;

            let priorities = [1.0];
            let queue_info = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family)
                .queue_priorities(&priorities)];
            let extensions = [khr::swapchain::NAME.as_ptr()];
            let device_info = vk::DeviceCreateInfo::default()
                .queue_create_infos(&queue_info)
                .enabled_extension_names(&extensions);
            let logical = instance
                .create_device(device, &device_info, None)
                .map_err(|e| format!("vkCreateDevice: {e}"))?;
            let mut ctx = PresentContext::new(logical);
            let queue = ctx.device.get_device_queue(family, 0);

            let caps = self
                .surface
                .get_physical_device_surface_capabilities(device, surface)
                .map_err(|e| format!("surface capabilities: {e}"))?;
            if !caps
                .supported_usage_flags
                .contains(vk::ImageUsageFlags::TRANSFER_DST)
            {
                return Err("display surface images can't be cleared with a transfer (no TRANSFER_DST usage)".into());
            }
            let formats = self
                .surface
                .get_physical_device_surface_formats(device, surface)
                .map_err(|e| format!("surface formats: {e}"))?;
            let format = formats
                .iter()
                .find(|f| f.format == vk::Format::B8G8R8A8_UNORM)
                .or_else(|| formats.first())
                .copied()
                .ok_or("display surface reports no formats")?;
            let swapchain_info = swapchain_parameters(surface, mode_extent, &caps, format)?;
            let swapchain_fns = khr::swapchain::Device::new(instance, &ctx.device);
            ctx.swapchain = swapchain_fns
                .create_swapchain(&swapchain_info, None)
                .map_err(|e| format!("vkCreateSwapchainKHR: {e}"))?;
            ctx.swapchain_fns = Some(swapchain_fns.clone());
            let created = report
                .swapchain
                .insert(SwapchainReport::from(&swapchain_info));
            let images = swapchain_fns
                .get_swapchain_images(ctx.swapchain)
                .map_err(|e| format!("swapchain images: {e}"))?;

            created.image_count = Some(images.len());

            ctx.pool = ctx
                .device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(family)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .map_err(|e| format!("command pool: {e}"))?;
            let command_buffer = ctx
                .device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(ctx.pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count(1),
                )
                .map_err(|e| format!("command buffer: {e}"))?[0];
            ctx.acquired = ctx
                .device
                .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
                .map_err(|e| format!("semaphore: {e}"))?;
            for _ in &images {
                let semaphore = ctx
                    .device
                    .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
                    .map_err(|e| format!("semaphore: {e}"))?;
                ctx.rendered.push(semaphore);
            }
            ctx.fence = ctx
                .device
                .create_fence(
                    &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                    None,
                )
                .map_err(|e| format!("fence: {e}"))?;

            let range = vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1);
            eprintln!("present: starting frame loop");
            let result = run_frames(
                started,
                Duration::from_secs_f64(seconds),
                report,
                |deadline, frame| {
                    ctx.device
                        .wait_for_fences(
                            &[ctx.fence],
                            true,
                            wait_ns(deadline, Instant::now(), "vkWaitForFences")?,
                        )
                        .map_err(|e| format!("vkWaitForFences: {e:?}"))?;
                    ctx.device
                        .reset_fences(&[ctx.fence])
                        .map_err(|e| format!("fence reset: {e}"))?;
                    let (index, _) = swapchain_fns
                        .acquire_next_image(
                            ctx.swapchain,
                            wait_ns(deadline, Instant::now(), "vkAcquireNextImageKHR")?,
                            ctx.acquired,
                            vk::Fence::null(),
                        )
                        .map_err(|e| format!("vkAcquireNextImageKHR: {e:?}"))?;
                    let acquired = Instant::now();
                    let image = images[index as usize];

                    ctx.device
                        .begin_command_buffer(
                            command_buffer,
                            &vk::CommandBufferBeginInfo::default()
                                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                        )
                        .map_err(|e| format!("begin command buffer: {e}"))?;
                    let to_transfer = vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::empty())
                        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(image)
                        .subresource_range(range);
                    ctx.device.cmd_pipeline_barrier(
                        command_buffer,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[to_transfer],
                    );
                    let color = vk::ClearColorValue {
                        float32: hue_color(frame),
                    };
                    ctx.device.cmd_clear_color_image(
                        command_buffer,
                        image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &color,
                        &[range],
                    );
                    let to_present = vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .dst_access_mask(vk::AccessFlags::empty())
                        .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(image)
                        .subresource_range(range);
                    ctx.device.cmd_pipeline_barrier(
                        command_buffer,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[to_present],
                    );
                    ctx.device
                        .end_command_buffer(command_buffer)
                        .map_err(|e| format!("end command buffer: {e}"))?;

                    let wait = [ctx.acquired];
                    let stages = [vk::PipelineStageFlags::TRANSFER];
                    let signal = [ctx.rendered[index as usize]];
                    let buffers = [command_buffer];
                    let submit = vk::SubmitInfo::default()
                        .wait_semaphores(&wait)
                        .wait_dst_stage_mask(&stages)
                        .command_buffers(&buffers)
                        .signal_semaphores(&signal);
                    ctx.device
                        .queue_submit(queue, &[submit], ctx.fence)
                        .map_err(|e| format!("vkQueueSubmit: {e}"))?;
                    let swapchains = [ctx.swapchain];
                    let indices = [index];
                    let present = vk::PresentInfoKHR::default()
                        .wait_semaphores(&signal)
                        .swapchains(&swapchains)
                        .image_indices(&indices);
                    swapchain_fns
                        .queue_present(queue, &present)
                        .map_err(|e| format!("vkQueuePresentKHR: {e}"))?;
                    Ok((acquired, Instant::now()))
                },
            );
            if let Err(error) = &result {
                eprintln!(
                    "present failed after {:.3}s and {} submitted presents: {error}",
                    report.seconds, report.submitted_presents
                );
            }
            eprintln!(
                "present: {} submitted presents, waiting for device idle and cleanup",
                report.submitted_presents
            );
            let finished = finish_frames(result, || ctx.device.device_wait_idle());
            ctx.waited = true;
            finished
        }
    }
}

// Never skip cleanup after a timeout, and preserve both failures if the driver
// also reports a lost device while draining the queue.
fn finish_frames(
    result: Result<(), String>,
    wait_idle: impl FnOnce() -> Result<(), vk::Result>,
) -> Result<(), String> {
    match (result, wait_idle()) {
        (result, Ok(())) => result,
        (Ok(()), Err(error)) => Err(format!("vkDeviceWaitIdle: {error:?}")),
        (Err(first), Err(error)) => Err(format!("{first}, vkDeviceWaitIdle: {error:?}")),
    }
}

// Stop starting frames at the requested duration. Allow the final in-flight frame
// one second to finish: a strict cutoff mid-vblank would fail healthy FIFO runs.
// Supervise the process separately because vkQueuePresentKHR and teardown
// have no timeout parameter.
fn wait_ns(deadline: Instant, now: Instant, stage: &str) -> Result<u64, String> {
    let remaining = deadline.saturating_duration_since(now);
    if remaining.is_zero() {
        return Err(format!("{stage}: presentation deadline expired"));
    }
    // The CLI caps the duration at ten minutes.
    Ok(remaining.as_nanos() as u64)
}

fn run_frames(
    started: Instant,
    duration: Duration,
    report: &mut PresentReport,
    mut draw: impl FnMut(Instant, u32) -> Result<(Instant, Instant), String>,
) -> Result<(), String> {
    let loop_start = Instant::now();
    let end = loop_start + duration;
    let deadline = end + Duration::from_secs(1);
    let mut previous = None;
    while Instant::now() < end {
        let result = draw(deadline, report.submitted_presents);
        report.seconds = loop_start.elapsed().as_secs_f64();
        let (acquired, submitted) = result?;
        report
            .time_to_first_present_ms
            .get_or_insert_with(|| submitted.duration_since(started).as_secs_f64() * 1000.0);
        report.submitted_presents += 1;
        // Ignore two startup intervals when swapchain images may be immediately available.
        if let Some(last) = previous
            && report.submitted_presents > 3
        {
            let interval = acquired.duration_since(last).as_secs_f64() * 1000.0;
            let mean = report.mean_interval_ms.get_or_insert(interval);
            *mean += (interval - *mean) / f64::from(report.submitted_presents - 3);
            report.min_interval_ms = Some(report.min_interval_ms.unwrap_or(interval).min(interval));
            report.max_interval_ms = Some(report.max_interval_ms.unwrap_or(interval).max(interval));
        }
        previous = Some(acquired);
        if Instant::now() >= deadline {
            return Err("vkQueuePresentKHR: presentation deadline exceeded".into());
        }
    }
    if report.submitted_presents == 0 {
        return Err("presentation deadline elapsed with no presents submitted".into());
    }
    Ok(())
}

/// Owns the objects of the present test and destroys them in order.
struct PresentContext {
    waited: bool,
    device: ash::Device,
    swapchain_fns: Option<khr::swapchain::Device>,
    swapchain: vk::SwapchainKHR,
    pool: vk::CommandPool,
    acquired: vk::Semaphore,
    rendered: Vec<vk::Semaphore>,
    fence: vk::Fence,
}

impl PresentContext {
    fn new(device: ash::Device) -> Self {
        Self {
            device,
            waited: false,
            swapchain_fns: None,
            swapchain: vk::SwapchainKHR::null(),
            pool: vk::CommandPool::null(),
            acquired: vk::Semaphore::null(),
            rendered: Vec::new(),
            fence: vk::Fence::null(),
        }
    }
}

impl Drop for PresentContext {
    fn drop(&mut self) {
        // SAFETY: all handles were created from `self.device`; waiting for idle first means
        // none are in use. Destroying null handles is a no-op.
        unsafe {
            if !self.waited {
                let _ = self.device.device_wait_idle();
            }
            self.device.destroy_fence(self.fence, None);
            for &semaphore in &self.rendered {
                self.device.destroy_semaphore(semaphore, None);
            }
            self.device.destroy_semaphore(self.acquired, None);
            self.device.destroy_command_pool(self.pool, None);
            if let Some(fns) = &self.swapchain_fns {
                fns.destroy_swapchain(self.swapchain, None);
            }
            self.device.destroy_device(None);
        }
    }
}

fn transform_names(flags: vk::SurfaceTransformFlagsKHR) -> Vec<String> {
    [
        (vk::SurfaceTransformFlagsKHR::IDENTITY, "identity"),
        (vk::SurfaceTransformFlagsKHR::ROTATE_90, "rotate_90"),
        (vk::SurfaceTransformFlagsKHR::ROTATE_180, "rotate_180"),
        (vk::SurfaceTransformFlagsKHR::ROTATE_270, "rotate_270"),
        (vk::SurfaceTransformFlagsKHR::HORIZONTAL_MIRROR, "mirror"),
        (
            vk::SurfaceTransformFlagsKHR::HORIZONTAL_MIRROR_ROTATE_90,
            "mirror_rotate_90",
        ),
        (
            vk::SurfaceTransformFlagsKHR::HORIZONTAL_MIRROR_ROTATE_180,
            "mirror_rotate_180",
        ),
        (
            vk::SurfaceTransformFlagsKHR::HORIZONTAL_MIRROR_ROTATE_270,
            "mirror_rotate_270",
        ),
        (vk::SurfaceTransformFlagsKHR::INHERIT, "inherit"),
    ]
    .into_iter()
    .filter(|(flag, _)| flags.contains(*flag))
    .map(|(_, name)| name.to_string())
    .collect()
}

/// A saturated colour that steps around the hue wheel, one full turn every 120 frames.
fn hue_color(frame: u32) -> [f32; 4] {
    let h = (frame % 120) as f32 / 20.0;
    let x = 1.0 - (h % 2.0 - 1.0).abs();
    let (r, g, b) = match h as u32 {
        0 => (1.0, x, 0.0),
        1 => (x, 1.0, 0.0),
        2 => (0.0, 1.0, x),
        3 => (0.0, x, 1.0),
        4 => (x, 0.0, 1.0),
        _ => (1.0, 0.0, x),
    };
    [r, g, b, 1.0]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ash::vk::Handle;

    const VISIBLE: vk::Extent2D = vk::Extent2D {
        width: 1280,
        height: 720,
    };

    #[test]
    fn surface_uses_the_mode_handle_plane_and_extent_in_create_info() {
        let modes = [1, 2].map(|handle| {
            vk::DisplayModePropertiesKHR::default()
                .display_mode(vk::DisplayModeKHR::from_raw(handle))
                .parameters(
                    vk::DisplayModeParametersKHR::default()
                        .visible_region(VISIBLE)
                        .refresh_rate(59940),
                )
        });
        let info = vk::DisplaySurfaceCreateInfoKHR::default()
            .display_mode(modes[1].display_mode)
            .plane_index(3)
            .plane_stack_index(2)
            .image_extent(VISIBLE)
            .alpha_mode(vk::DisplayPlaneAlphaFlagsKHR::OPAQUE)
            .transform(vk::SurfaceTransformFlagsKHR::IDENTITY);
        let created = surface_parameters(&info, &modes, 1, 3).unwrap();
        assert_eq!(created.mode_index, 1);
        assert_eq!(created.mode.refresh_mhz, 59940);
        assert_eq!((created.plane_index, created.plane_stack_index), (3, 2));
        assert_eq!(created.extent, (1280, 720));
        assert_eq!(created.alpha_mode, "OPAQUE");
        assert_eq!(created.transform, "IDENTITY");
        for wrong in [
            info.display_mode(modes[0].display_mode),
            info.plane_index(4),
            info.image_extent(VISIBLE.height(719)),
        ] {
            assert!(surface_parameters(&wrong, &modes, 1, 3).is_err());
        }
    }

    #[test]
    fn plane_must_support_the_selected_mode_at_origin_with_opaque_alpha() {
        let caps = vk::DisplayPlaneCapabilitiesKHR::default()
            .supported_alpha(vk::DisplayPlaneAlphaFlagsKHR::OPAQUE)
            .max_src_extent(VISIBLE)
            .max_dst_extent(VISIBLE);
        let query = |plane| match plane {
            0 => Err("driver error".into()),
            1 => Ok(caps.supported_alpha(vk::DisplayPlaneAlphaFlagsKHR::GLOBAL)),
            2 => Ok(caps.max_dst_extent(VISIBLE.width(640))),
            3 => Ok(caps.min_src_position(vk::Offset2D { x: 1, y: 0 })),
            _ => Ok(caps),
        };
        assert_eq!(choose_plane(&[0, 1, 2, 3, 4], VISIBLE, query), Ok(4));
        let error = choose_plane(&[0, 1, 2, 3], VISIBLE, query).unwrap_err();
        for detail in ["driver error", "no OPAQUE", "1280x720", "plane 3"] {
            assert!(error.contains(detail));
        }
    }

    fn capabilities() -> vk::SurfaceCapabilitiesKHR {
        vk::SurfaceCapabilitiesKHR::default()
            .current_extent(VISIBLE)
            .max_image_extent(VISIBLE)
            .min_image_count(2)
            .current_transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
            .supported_transforms(vk::SurfaceTransformFlagsKHR::IDENTITY)
            .supported_composite_alpha(vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED)
    }

    fn swapchain(caps: vk::SurfaceCapabilitiesKHR) -> Result<SwapchainReport, String> {
        let format = vk::SurfaceFormatKHR::default()
            .format(vk::Format::B8G8R8A8_UNORM)
            .color_space(vk::ColorSpaceKHR::SRGB_NONLINEAR);
        swapchain_parameters(vk::SurfaceKHR::null(), VISIBLE, &caps, format)
            .map(|info| SwapchainReport::from(&info))
    }

    #[test]
    fn reject_different_fixed_or_out_of_bounds_variable_extent_before_creation() {
        let caps = capabilities();
        let error = swapchain(caps.current_extent(VISIBLE.width(640))).unwrap_err();
        assert!(error.contains("640x720") && error.contains("1280x720"));
        let variable = caps.current_extent(vk::Extent2D {
            width: u32::MAX,
            height: u32::MAX,
        });
        assert!(swapchain(variable.max_image_extent(VISIBLE.height(480))).is_err());
        let params = swapchain(variable).unwrap();
        assert_eq!(params.extent, (1280, 720));
        assert_eq!(params.min_image_count, 2);
        assert_eq!(params.image_count, None);
        assert_eq!(params.format, "B8G8R8A8_UNORM");
        assert_eq!(params.color_space, "SRGB_NONLINEAR");
        assert_eq!(params.present_mode, "FIFO");
        assert_eq!(params.composite_alpha, "POST_MULTIPLIED");
        assert_eq!(params.pre_transform, "IDENTITY");
    }

    #[test]
    fn no_implicit_rotation_or_unsupported_alpha() {
        let caps = capabilities();
        let rotated = vk::SurfaceTransformFlagsKHR::ROTATE_90;
        for invalid in [
            caps.current_transform(rotated),
            caps.supported_transforms(rotated),
        ] {
            assert!(
                swapchain(invalid)
                    .unwrap_err()
                    .contains("unsupported orientation")
            );
        }
        assert!(
            swapchain(caps.supported_composite_alpha(vk::CompositeAlphaFlagsKHR::empty()))
                .unwrap_err()
                .contains("composite alpha")
        );
        assert_eq!(
            swapchain(caps.supported_composite_alpha(
                vk::CompositeAlphaFlagsKHR::OPAQUE | vk::CompositeAlphaFlagsKHR::INHERIT
            ))
            .unwrap()
            .composite_alpha,
            "OPAQUE"
        );
    }

    #[test]
    fn waits_share_a_finite_budget_and_expire() {
        let now = Instant::now();
        let deadline = now + Duration::from_millis(2);
        assert_eq!(wait_ns(deadline, now, "fence"), Ok(2_000_000));
        assert_eq!(
            wait_ns(deadline, now + Duration::from_millis(1), "image"),
            Ok(1_000_000)
        );
        assert!(
            wait_ns(deadline, deadline, "image")
                .unwrap_err()
                .contains("image")
        );
    }

    #[test]
    fn failed_frame_preserves_progress_and_stops() {
        let mut report = PresentReport::default();
        let now = Instant::now();
        let result = run_frames(now, Duration::from_secs(5), &mut report, |_, n| {
            if n == 4 {
                return Err("vkWaitForFences: TIMEOUT".into());
            }
            let acquired = now + Duration::from_millis(u64::from(n) * 16);
            Ok((acquired, acquired + Duration::from_millis(7)))
        });
        assert_eq!(result.unwrap_err(), "vkWaitForFences: TIMEOUT");
        assert_eq!(report.submitted_presents, 4);
        assert_eq!(report.mean_interval_ms, Some(16.0));
        assert_eq!(report.time_to_first_present_ms, Some(7.0));
    }

    #[test]
    fn expired_wait_runs_cleanup_and_records_both_failures() {
        let start = Instant::now();
        let mut report = PresentReport::default();
        let result = run_frames(start, Duration::from_secs(1), &mut report, |_, _| {
            wait_ns(start, Instant::now(), "vkAcquireNextImageKHR")?;
            unreachable!()
        });
        let mut cleaned = false;
        let error = finish_frames(result, || {
            cleaned = true;
            Err(vk::Result::ERROR_DEVICE_LOST)
        })
        .unwrap_err();
        assert!(cleaned);
        assert!(error.contains("vkAcquireNextImageKHR: presentation deadline expired"));
        assert!(error.contains("vkDeviceWaitIdle: ERROR_DEVICE_LOST"));
        assert_eq!(report.submitted_presents, 0);
        assert_eq!(report.time_to_first_present_ms, None);
        assert!(report.seconds <= start.elapsed().as_secs_f64());
    }

    #[test]
    fn no_frames_is_a_failure() {
        let mut report = PresentReport::default();
        assert!(
            run_frames(
                Instant::now(),
                Duration::ZERO,
                &mut report,
                |_, _| unreachable!()
            )
            .is_err()
        );
    }

    #[test]
    fn hue_stays_in_range() {
        for frame in 0..240 {
            assert!(hue_color(frame).iter().all(|c| (0.0..=1.0).contains(c)));
        }
    }
}
