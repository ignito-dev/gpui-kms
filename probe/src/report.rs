//! The probe's findings, as plain data that renders to text or JSON.

use serde::{Deserialize, Serialize};

pub use gpui_kms_mode::Timing as VulkanMode;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Report {
    pub probe_version: String,
    pub args: Vec<String>,
    pub exit_code: u8,
    pub elapsed_ms: f64,
    pub inventory: Outcome,
    pub acquisition: Outcome,
    pub presentation: Outcome,
    #[serde(default)]
    pub release: Outcome,
    pub kernel: Option<String>,
    pub seat: SeatReport,
    pub drm_devices: Vec<DrmDevice>,
    pub vulkan: Option<VulkanReport>,
    pub input_devices: Vec<InputDevice>,
    /// The preflight choice. Retained even if acquisition or presentation fails.
    pub selection: Option<Selection>,
    /// Problems that stop gpui-kms from running, most fundamental first.
    pub blockers: Vec<Finding>,
    /// Problems that limit gpui-kms without stopping it.
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub code: Blocker,
    pub message: String,
}

/// Why gpui-kms can't run. The discriminant is the probe's exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Blocker {
    NoDrmDevice = 10,
    DrmOpenFailed = 11,
    NoConnectedConnector = 12,
    VulkanLoaderMissing = 20,
    VulkanDisplayExtensionsMissing = 21,
    NoVulkanDeviceForDrmDevice = 22,
    VulkanDisplayLookupFailed = 23,
    NoMatchingVulkanMode = 24,
    NoVulkanPlaneForDisplay = 25,
    UnsupportedOrientation = 26,
    AcquireFailed = 30,
    PresentFailed = 31,
    ReleaseFailed = 32,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SeatReport {
    pub euid: u32,
    pub user_groups: Vec<String>,
    pub xdg_session_id: Option<String>,
    pub xdg_seat: Option<String>,
    pub xdg_vtnr: Option<String>,
    pub active_vt: Option<String>,
    pub seatd_socket: bool,
    pub logind_running: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DrmDevice {
    pub path: String,
    /// `st_rdev` of the node, used to match it to a Vulkan physical device.
    pub dev: u64,
    pub driver: Option<String>,
    pub driver_version: Option<String>,
    pub driver_description: Option<String>,
    pub open_error: Option<String>,
    pub atomic: Option<bool>,
    pub dumb_buffers: Option<bool>,
    pub prime_import: Option<bool>,
    pub prime_export: Option<bool>,
    pub addfb2_modifiers: Option<bool>,
    pub query_errors: Vec<String>,
    pub cursor_size: Option<(u64, u64)>,
    /// Whether this process could become DRM master (no compositor holds the device).
    pub master_available: Option<bool>,
    pub connectors: Vec<Connector>,
    pub crtcs: Vec<Crtc>,
    pub planes: Vec<Plane>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Connector {
    pub id: u32,
    pub name: String,
    pub connected: Option<bool>,
    pub subpixel: String,
    pub physical_size_mm: Option<(u32, u32)>,
    /// Mounting orientation from DRM, independent of Vulkan transform support.
    pub panel_orientation: Option<String>,
    pub crtc: Option<u32>,
    pub modes: Vec<Mode>,
    /// Filled in by the Vulkan probe for connected connectors.
    pub vulkan: Option<VulkanDisplay>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mode {
    pub name: String,
    pub width: u16,
    pub height: u16,
    /// The kernel's integer refresh rate (Hz).
    pub vrefresh: u32,
    /// Refresh rate in millihertz, computed as in wgpu-hal 31.0.1.
    pub refresh_mhz: u32,
    pub preferred: bool,
    /// Whether this is the mode the CRTC currently scans out (set by firmware or splash).
    pub current: bool,
    pub interlaced: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Crtc {
    pub id: u32,
    pub mode: Option<String>,
    pub framebuffer: Option<u32>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Plane {
    pub id: u32,
    pub kind: String,
    pub crtc: Option<u32>,
    pub possible_crtcs: Vec<u32>,
    pub format_count: usize,
    pub xrgb8888: bool,
    pub argb8888: bool,
    /// Names of the values the plane's `rotation` property accepts, if it has one.
    pub rotation: Option<Vec<String>>,
    pub current_rotation: Option<Vec<String>>,
    pub formats: Vec<String>,
    /// None if the kernel did not supply a usable IN_FORMATS blob.
    pub modifiers: Option<Vec<Modifier>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Modifier {
    pub modifier: String,
    pub formats: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct VulkanReport {
    pub loader_version: Option<String>,
    pub load_error: Option<String>,
    pub instance_extensions: Option<DisplayExtensions>,
    pub instance_error: Option<String>,
    pub physical_devices: Vec<PhysicalDevice>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DisplayExtensions {
    pub khr_surface: bool,
    pub khr_display: bool,
    pub ext_direct_mode_display: bool,
    pub ext_acquire_drm_display: bool,
}

impl DisplayExtensions {
    pub fn all(&self) -> bool {
        self.khr_surface
            && self.khr_display
            && self.ext_direct_mode_display
            && self.ext_acquire_drm_display
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PhysicalDevice {
    pub index: usize,
    pub name: String,
    pub kind: String,
    pub api_version: String,
    pub driver: Option<String>,
    pub driver_info: Option<String>,
    pub vendor_id: u32,
    pub device_id: u32,
    /// Vendor-defined encoding, not necessarily a Vulkan version.
    pub driver_version: u32,
    pub extension_error: Option<String>,
    pub swapchain: Option<bool>,
    pub physical_device_drm: Option<bool>,
    pub external_memory_dma_buf: Option<bool>,
    pub external_memory_fd: Option<bool>,
    pub image_drm_format_modifier: Option<bool>,
    pub drm_primary: Option<(i64, i64)>,
    pub drm_render: Option<(i64, i64)>,
    /// The DRM device path this physical device drives, if any matched.
    pub drm_device: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct VulkanDisplay {
    pub physical_device: usize,
    pub error: Option<String>,
    pub name: Option<String>,
    pub physical_dimensions_mm: Option<(u32, u32)>,
    pub physical_resolution: Option<(u32, u32)>,
    pub supported_transforms: Option<Vec<String>>,
    pub modes: Vec<VulkanMode>,
    /// Vulkan display-plane indices (not DRM plane ids) that can show this display.
    pub plane_indices: Vec<u32>,
    pub acquire: Option<AcquireReport>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct AcquireReport {
    pub error: Option<String>,
    pub elapsed_ms: f64,
    /// vkAcquireDrmDisplayEXT succeeded, even if surface creation later failed.
    #[serde(default)]
    pub acquired: bool,
    pub release_error: Option<String>,
    pub surface: Option<SurfaceReport>,
    pub min_image_count: Option<u32>,
    pub max_image_count: Option<u32>,
    pub formats: Option<Vec<String>>,
    pub present_modes: Option<Vec<String>>,
    pub query_errors: Vec<String>,
    pub supported_usage: Option<String>,
    pub present: Option<PresentReport>,
}

/// Parameters accepted by vkCreateDisplayPlaneSurfaceKHR.
#[derive(Debug, Serialize, Deserialize)]
pub struct SurfaceReport {
    pub mode_index: usize,
    pub mode: VulkanMode,
    pub plane_index: u32,
    pub plane_stack_index: u32,
    pub extent: (u32, u32),
    pub transform: String,
    pub alpha_mode: String,
    pub global_alpha: f32,
}

/// Parameters accepted by vkCreateSwapchainKHR, plus the enumerated image count.
#[derive(Debug, Serialize, Deserialize)]
pub struct SwapchainReport {
    pub format: String,
    pub color_space: String,
    pub extent: (u32, u32),
    pub min_image_count: u32,
    pub image_count: Option<usize>,
    pub present_mode: String,
    pub composite_alpha: String,
    pub pre_transform: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PresentReport {
    pub error: Option<String>,
    pub elapsed_ms: f64,
    pub swapchain: Option<SwapchainReport>,
    /// Successful vkQueuePresentKHR returns, including suboptimal success.
    #[serde(alias = "frames")]
    pub submitted_presents: u32,
    /// Neither flip completion nor panel visibility is measured by this probe.
    pub completed_flips: Option<u32>,
    pub visible_pixels: Option<bool>,
    pub seconds: f64,
    pub mean_interval_ms: Option<f64>,
    pub min_interval_ms: Option<f64>,
    pub max_interval_ms: Option<f64>,
    /// From presentation setup to the first successful vkQueuePresentKHR return.
    pub time_to_first_present_ms: Option<f64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct InputDevice {
    pub devnode: String,
    pub name: Option<String>,
    pub seat: String,
    pub kinds: Vec<String>,
    pub touchscreen: Option<bool>,
    pub calibration_matrix: Option<String>,
    pub output_name: Option<String>,
    pub bus: Option<String>,
    pub axes: Option<Vec<InputAxis>>,
    pub readable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Selection {
    pub device: String,
    pub connector: String,
    pub mode: Mode,
    pub reason: String,
    pub vulkan_refresh_mhz: u32,
    pub vulkan_plane_index: u32,
    pub physical_device: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct InputAxis {
    pub name: String,
    pub minimum: i32,
    pub maximum: i32,
    pub resolution: i32,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    #[default]
    NotRequested,
    Skipped,
    Passed,
    Failed,
}

impl Report {
    pub fn block(&mut self, code: Blocker, message: impl Into<String>) {
        self.blockers.push(Finding {
            code,
            message: message.into(),
        });
    }

    pub fn warn(&mut self, message: impl Into<String>) {
        self.warnings.push(message.into());
    }

    /// Lowest blocker wins. Preserve a failed acquisition (30) or presentation
    /// (31) ahead of a concurrent release failure (32), retaining both findings.
    pub fn blocker_code(&self) -> u8 {
        self.blockers
            .iter()
            .map(|finding| finding.code)
            .min()
            .map_or(0, |code| code as u8)
    }
}
