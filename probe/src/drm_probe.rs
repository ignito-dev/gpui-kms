//! DRM/KMS discovery: devices, connectors, modes, CRTCs and planes.

use std::{
    ffi::CStr,
    fs::{File, OpenOptions},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

use drm::control::{self, Device as _, ModeFlags, ModeTypeFlags, connector, property};

use crate::report::{Connector, Crtc, DrmDevice, Mode, Modifier, Plane};

/// An open DRM card node.
pub struct Card(File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl drm::Device for Card {}
impl control::Device for Card {}

impl Card {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)
            .map(Card)
    }
}

/// Lists DRM primary nodes (`/dev/dri/cardN`).
pub fn card_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| is_card_name(path))
                .collect()
        })
        .unwrap_or_default();
    paths.sort_by_key(|p| {
        p.file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name[4..].parse::<u32>().ok())
    });
    paths
}

fn is_card_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("card"))
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Probes one card. Never fails: problems are recorded in the returned report.
pub fn probe_card(path: &Path) -> (DrmDevice, Option<Card>) {
    let mut report = DrmDevice {
        path: path.display().to_string(),
        ..Default::default()
    };
    let card = match Card::open(path) {
        Ok(card) => card,
        Err(error) => {
            report.open_error = Some(error.to_string());
            return (report, None);
        }
    };
    report.dev = card.0.metadata().map(|meta| meta.rdev()).unwrap_or(0);

    if let Ok(driver) = drm::Device::get_driver(&card) {
        let (major, minor, patch) = driver.version;
        report.driver_version = Some(format!("{major}.{minor}.{patch}"));
        report.driver = Some(driver.name().to_string_lossy().into_owned());
        report.driver_description = Some(driver.description().to_string_lossy().into_owned());
    }
    // Universal planes expose primary and cursor planes too; atomic implies it.
    let _ = drm::Device::set_client_capability(&card, drm::ClientCapability::UniversalPlanes, true);
    report.atomic =
        match drm::Device::set_client_capability(&card, drm::ClientCapability::Atomic, true) {
            Ok(()) => Some(true),
            Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::EOPNOTSUPP)) => {
                Some(false)
            }
            Err(e) => {
                report.query_errors.push(format!("atomic: {e}"));
                None
            }
        };
    use drm::DriverCapability as Cap;
    let mut cap = |key: Cap| {
        drm::Device::get_driver_capability(&card, key)
            .map_err(|e| report.query_errors.push(format!("{key:?}: {e}")))
            .ok()
    };
    report.dumb_buffers = cap(Cap::DumbBuffer).map(|v| v != 0);
    report.addfb2_modifiers = cap(Cap::AddFB2Modifiers).map(|v| v != 0);
    let prime = cap(Cap::Prime);
    report.prime_import = prime.map(|v| v & u64::from(drm_ffi::DRM_PRIME_CAP_IMPORT) != 0);
    report.prime_export = prime.map(|v| v & u64::from(drm_ffi::DRM_PRIME_CAP_EXPORT) != 0);
    report.cursor_size = cap(Cap::CursorWidth).zip(cap(Cap::CursorHeight));
    // Opening the node made us master if nobody else was; otherwise this fails with EBUSY or
    // EACCES. Keep master until the probe exits: the kernel makes any later opener master
    // while the device has none, and a Mesa driver that opens the node during Vulkan init
    // and finds itself master keeps that fd, which makes vkAcquireDrmDisplayEXT fail
    // (Mesa 25.0). gpui-kms itself must take master before creating its Vulkan instance.
    report.master_available = Some(match drm::Device::acquire_master_lock(&card) {
        Ok(()) => true,
        Err(e) => {
            report.query_errors.push(format!("DRM_SET_MASTER: {e}"));
            false
        }
    });

    let resources = match card.resource_handles() {
        Ok(resources) => resources,
        Err(e) => {
            report.query_errors.push(format!("DRM resources: {e}"));
            return (report, Some(card));
        }
    };

    for &crtc in resources.crtcs() {
        if let Ok(info) = card.get_crtc(crtc) {
            report.crtcs.push(Crtc {
                id: u32::from(crtc),
                mode: info.mode().map(|mode| describe_mode(&mode)),
                framebuffer: info.framebuffer().map(u32::from),
            });
        }
    }

    for &handle in resources.connectors() {
        // `false`: don't force a probe of the sink; use the kernel's cached state.
        let Ok(info) = card.get_connector(handle, false).inspect_err(|e| {
            report
                .query_errors
                .push(format!("connector {}: {e}", u32::from(handle)));
        }) else {
            continue;
        };
        let crtc = info
            .current_encoder()
            .and_then(|encoder| card.get_encoder(encoder).ok())
            .and_then(|encoder| encoder.crtc());
        let current_mode = crtc
            .and_then(|crtc| card.get_crtc(crtc).ok())
            .and_then(|info| info.mode());
        let modes = info
            .modes()
            .iter()
            .map(|mode| mode_report(mode, current_mode.as_ref()))
            .collect();
        report.connectors.push(Connector {
            id: u32::from(handle),
            name: connector_name(&info),
            connected: match info.state() {
                connector::State::Connected => Some(true),
                connector::State::Disconnected => Some(false),
                connector::State::Unknown => None,
            },
            subpixel: format!("{:?}", info.subpixel()),
            physical_size_mm: info.size().filter(|&(w, h)| w > 0 && h > 0),
            panel_orientation: panel_orientation(&card, handle),
            crtc: crtc.map(u32::from),
            modes,
            vulkan: None,
        });
    }

    if let Ok(planes) = card
        .plane_handles()
        .inspect_err(|e| report.query_errors.push(format!("planes: {e}")))
    {
        for handle in planes {
            let Ok(info) = card.get_plane(handle).inspect_err(|e| {
                report
                    .query_errors
                    .push(format!("plane {}: {e}", u32::from(handle)));
            }) else {
                continue;
            };
            let mut plane = Plane {
                id: u32::from(handle),
                kind: "unknown".into(),
                crtc: info.crtc().map(u32::from),
                possible_crtcs: resources
                    .filter_crtcs(info.possible_crtcs())
                    .into_iter()
                    .map(u32::from)
                    .collect(),
                format_count: info.formats().len(),
                xrgb8888: info
                    .formats()
                    .contains(&(drm::buffer::DrmFourcc::Xrgb8888 as u32)),
                argb8888: info
                    .formats()
                    .contains(&(drm::buffer::DrmFourcc::Argb8888 as u32)),
                formats: info.formats().iter().copied().map(fourcc).collect(),
                ..Default::default()
            };
            if let Ok(properties) = card.get_properties(handle).inspect_err(|e| {
                report
                    .query_errors
                    .push(format!("plane {} properties: {e}", plane.id));
            }) {
                // Empty means the property is absent, None means the query failed.
                plane.rotation = Some(Vec::new());
                for (&prop, &value) in properties.iter() {
                    let Ok(prop_info) = card.get_property(prop) else {
                        if plane.rotation.as_ref().is_some_and(Vec::is_empty) {
                            plane.rotation = None;
                        }
                        report.query_errors.push(format!(
                            "plane {}: property {} unavailable",
                            plane.id,
                            u32::from(prop)
                        ));
                        continue;
                    };
                    match prop_info.name().to_bytes() {
                        b"type" => {
                            if let property::Value::Enum(Some(entry)) =
                                prop_info.value_type().convert_value(value)
                            {
                                plane.kind = entry.name().to_string_lossy().into_owned();
                            }
                        }
                        b"rotation" => {
                            if let Some((supported, active)) = rotation(&card, prop, value) {
                                plane.rotation = Some(supported);
                                plane.current_rotation = Some(active);
                            } else {
                                plane.rotation = None;
                            }
                        }
                        b"IN_FORMATS" if value != 0 => {
                            plane.modifiers = card
                                .get_property_blob(value)
                                .ok()
                                .and_then(|blob| modifiers(&blob));
                            if plane.modifiers.is_none() {
                                report.query_errors.push(format!(
                                    "plane {}: unreadable or invalid IN_FORMATS",
                                    plane.id
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            }
            report.planes.push(plane);
        }
    }

    (report, Some(card))
}

fn panel_orientation(card: &Card, handle: connector::Handle) -> Option<String> {
    card.get_properties(handle)
        .ok()?
        .iter()
        .find_map(|(&prop, &value)| {
            let info = card.get_property(prop).ok()?;
            if info.name().to_bytes() == b"panel orientation"
                && let property::Value::Enum(Some(entry)) = info.value_type().convert_value(value)
            {
                return Some(entry.name().to_string_lossy().into_owned());
            }
            None
        })
}

/// The kernel's name for a connector, such as `HDMI-A-1`.
pub fn connector_name(info: &connector::Info) -> String {
    format!("{}-{}", info.interface().as_str(), info.interface_id())
}

/// Match wgpu-hal 31.0.1 src/vulkan/drm.rs. Mesa 25 divides by max(vscan, 1)
/// as well, so for vscan > 1 the exact Vulkan intersection may be empty.
pub fn refresh_mhz(mode: &control::Mode) -> u32 {
    let htotal = f64::from(mode.hsync().2);
    let vtotal = f64::from(mode.vsync().2);
    if htotal == 0.0 || vtotal == 0.0 {
        return 0;
    }
    ((f64::from(mode.clock()) * 1000.0 / (htotal * vtotal)) * 1000.0).round() as u32
}

fn mode_report(mode: &control::Mode, current: Option<&control::Mode>) -> Mode {
    let (width, height) = mode.size();
    Mode {
        name: mode.name().to_string_lossy().into_owned(),
        width,
        height,
        vrefresh: mode.vrefresh(),
        refresh_mhz: refresh_mhz(mode),
        preferred: mode.mode_type().contains(ModeTypeFlags::PREFERRED),
        // CRTC modes can lose connector metadata (e.g. the preferred flag).
        current: current
            .is_some_and(|c| c.size() == mode.size() && refresh_mhz(c) == refresh_mhz(mode)),
        interlaced: mode.flags().contains(ModeFlags::INTERLACE),
    }
}

fn describe_mode(mode: &control::Mode) -> String {
    let (width, height) = mode.size();
    format!(
        "{width}x{height}@{:.3}",
        f64::from(refresh_mhz(mode)) / 1000.0
    )
}

/// The value names a bitmask property accepts. The `drm` crate drops these for bitmasks.
fn rotation(card: &Card, prop: property::Handle, value: u64) -> Option<(Vec<String>, Vec<String>)> {
    let mut enums = Vec::new();
    drm_ffi::mode::get_property(
        card.as_fd(),
        prop.into(),
        Some(&mut Vec::new()),
        Some(&mut enums),
    )
    .ok()?;
    let mut supported = Vec::new();
    let mut active = Vec::new();
    for entry in enums {
        let bytes = entry.name.map(|c| c as u8);
        let name = CStr::from_bytes_until_nul(&bytes)
            .ok()?
            .to_string_lossy()
            .into_owned();
        if entry.value < 64 && value & (1 << entry.value) != 0 {
            active.push(name.clone());
        }
        supported.push(name);
    }
    (!supported.is_empty()).then_some((supported, active))
}

fn fourcc(value: u32) -> String {
    let bytes = value.to_le_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        format!("0x{value:08x}")
    }
}

/// Decode the native-endian drm_format_modifier_blob v1 without assuming alignment.
/// Each modifier covers a sliding 64-format window, not every format on the plane.
fn modifiers(blob: &[u8]) -> Option<Vec<Modifier>> {
    let field =
        |offset| Some(u32::from_ne_bytes(blob.get(offset..offset + 4)?.try_into().ok()?) as usize);
    if field(0)? != 1 || field(4)? != 0 {
        return None;
    }
    let table = |length: usize, offset: usize, stride: usize| {
        blob.get(offset..offset.checked_add(length.checked_mul(stride)?)?)
    };
    let formats = table(field(8)?, field(12)?, 4)?;
    let entries = table(field(16)?, field(20)?, 24)?;
    entries
        .as_chunks::<24>()
        .0
        .iter()
        .map(|entry| {
            let mask = u64::from_ne_bytes(entry[..8].try_into().ok()?);
            let base = u32::from_ne_bytes(entry[8..12].try_into().ok()?) as usize;
            let value = u64::from_ne_bytes(entry[16..].try_into().ok()?);
            let mut names = Vec::new();
            for bit in 0..64 {
                if mask & (1 << bit) != 0 {
                    let index = base.checked_add(bit)?.checked_mul(4)?;
                    let raw = formats.get(index..)?.first_chunk::<4>()?;
                    names.push(fourcc(u32::from_ne_bytes(*raw)));
                }
            }
            Some(Modifier {
                modifier: format!("0x{value:016x}"),
                formats: names,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_formats_use_mask_and_offset() {
        let mut blob: Vec<_> = [1u32, 0, 3, 24, 1, 40]
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect();
        blob.extend(b"XR24AR24NV12    ");
        blob.extend(2u64.to_ne_bytes());
        blob.extend(1u32.to_ne_bytes());
        blob.extend(0u32.to_ne_bytes());
        blob.extend(0x1234u64.to_ne_bytes());
        let entries = modifiers(&blob).unwrap();
        assert_eq!(entries[0].formats, ["NV12"]);
        assert_eq!(entries[0].modifier, "0x0000000000001234");
        assert!(modifiers(&blob[..63]).is_none());
        blob[40..48].copy_from_slice(&4u64.to_ne_bytes());
        assert!(modifiers(&blob).is_none());
    }

    #[test]
    fn hal_rate_is_independent_of_vscan_and_interlace() {
        for vscan in [0, 1, 2, 3] {
            for interlaced in [false, true] {
                let raw = drm_ffi::drm_mode_modeinfo {
                    htotal: 2200,
                    vtotal: 1125,
                    clock: 148352,
                    vscan,
                    flags: if interlaced {
                        ModeFlags::INTERLACE.bits()
                    } else {
                        0
                    },
                    ..Default::default()
                };
                let mode = mode_report(&raw.into(), None);
                assert_eq!(mode.refresh_mhz, 59940);
                assert_eq!(mode.interlaced, interlaced);
            }
        }
        assert_eq!(
            refresh_mhz(&drm_ffi::drm_mode_modeinfo::default().into()),
            0
        );
    }

    #[test]
    fn refresh_uses_fractional_hz_and_ignores_mode_type_for_current() {
        let raw = drm_ffi::drm_mode_modeinfo {
            hdisplay: 1920,
            vdisplay: 1080,
            htotal: 2200,
            vtotal: 1125,
            clock: 148352,
            ..Default::default()
        };
        let current = control::Mode::from(raw);
        let mode = control::Mode::from(drm_ffi::drm_mode_modeinfo {
            type_: ModeTypeFlags::PREFERRED.bits(),
            ..raw
        });
        let report = mode_report(&mode, Some(&current));
        assert_eq!(report.refresh_mhz, 59940);
        assert!(report.current && report.preferred);
    }
}
