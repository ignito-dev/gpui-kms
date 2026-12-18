use crate::{
    KmsOptions, ModeChoice, Startup, Timing,
    seat::{SeatDevice, Session},
};
use anyhow::{Context, Result, bail, ensure};
use drm::control::{
    self, Device as _, Mode, ModeTypeFlags,
    connector::{self, SubPixel},
};
use gpui::{Bounds, DisplayId, Pixels, PlatformDisplay, px, size};
use gpui_kms_mode::{Candidate, Match, select_mode};
use std::{
    ffi::OsStr,
    os::fd::{AsFd, BorrowedFd},
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq)]
/// Determine the scale shared by rendering and input coordinates.
pub enum ScaleChoice {
    /// Use this many device pixels per logical pixel.
    Fixed(f32),
    /// Divide the estimated panel DPI by the reference DPI. Missing or
    /// implausible dimensions fall back to a scale of 1.0.
    FromPhysicalSize { reference_dpi: f32 },
}

impl Default for ScaleChoice {
    fn default() -> Self {
        Self::Fixed(1.)
    }
}

impl ScaleChoice {
    pub(crate) fn validate(self) -> Result<()> {
        let n = match self {
            Self::Fixed(value) => value,
            Self::FromPhysicalSize { reference_dpi } => reference_dpi,
        };
        ensure!(
            n.is_finite() && n > 0.,
            "invalid scale or reference DPI: {n}"
        );
        Ok(())
    }

    fn resolve(self, timing: Timing, mm: Option<(u32, u32)>) -> Result<f32> {
        self.validate()?;
        let scale = match self {
            Self::Fixed(n) => n,
            Self::FromPhysicalSize { reference_dpi } => {
                let dpi = mm.and_then(|(w, h)| {
                    let x = timing.width as f32 * 25.4 / w as f32;
                    let y = timing.height as f32 * 25.4 / h as f32;
                    // Reject placeholder EDID sizes and badly mismatched aspect ratios.
                    ((20.0..=1000.0).contains(&x)
                        && (20.0..=1000.0).contains(&y)
                        && (0.8..=1.25).contains(&(x / y)))
                    .then_some((x + y) / 2.)
                });
                match dpi {
                    Some(n) => n / reference_dpi,
                    None => {
                        log::warn!(
                            "missing or implausible display size {mm:?} mm for {timing:?}, using scale 1.0"
                        );
                        1.
                    }
                }
            }
        };
        ensure!(
            scale.is_finite()
                && scale > 0.
                && (timing.width.max(timing.height) as f32 / scale).is_finite(),
            "unrepresentable display scale {scale}"
        );
        Ok(scale)
    }
}

fn card_index(path: &Path) -> Option<u32> {
    let digits = path.to_str()?.strip_prefix("/dev/dri/card")?;
    digits
        .bytes()
        .all(|c| c.is_ascii_digit())
        .then(|| digits.parse().ok())?
}

fn card_paths(seat: &str, requested: Option<&Path>) -> Result<Vec<PathBuf>> {
    let mut cards = udev::Enumerator::new()?;
    cards.match_subsystem("drm")?;
    let mut paths = Vec::new();
    for device in cards.scan_devices()? {
        let Some(path) = device.devnode() else {
            continue;
        };
        if card_index(path).is_some()
            && requested.is_none_or(|p| p == path)
            && device
                .property_value("ID_SEAT")
                .unwrap_or(OsStr::new("seat0"))
                == seat
        {
            paths.push(path.to_owned());
        }
    }
    paths.sort_by_key(|path| card_index(path));
    ensure!(
        !paths.is_empty(),
        "udev found no DRM primary node for seat {seat}, requested {requested:?}"
    );
    Ok(paths)
}

// Match the probe and wgpu-hal 31's DRM timing calculation. Integer vrefresh
// loses fractional rates, and vscan/interlace are not applied by this path.
fn timing(mode: &Mode) -> Timing {
    let (width, height) = mode.size();
    let total = f64::from(mode.hsync().2) * f64::from(mode.vsync().2);
    let refresh_mhz = if total == 0. {
        0
    } else {
        (f64::from(mode.clock()) * 1000. / total * 1000.).round() as u32
    };
    Timing {
        width: width.into(),
        height: height.into(),
        refresh_mhz,
    }
}

fn edid(card: &DrmOutputCard, handle: connector::Handle) -> Option<Vec<u8>> {
    card.get_properties(handle)
        .ok()?
        .iter()
        .find_map(|(&prop, &id)| {
            let info = card.get_property(prop).ok()?;
            if info.name().to_bytes() == b"EDID" && id != 0 {
                card.get_property_blob(id).ok()
            } else {
                None
            }
        })
}

fn display_uuid(path: &Path, connector: &str, edid: Option<&[u8]>) -> Uuid {
    if let Some(block) = edid.and_then(|bytes| bytes.get(..128))
        && block[..8] == [0, 255, 255, 255, 255, 255, 255, 0]
        && block.iter().copied().fold(0u8, u8::wrapping_add) == 0
        && block[8..10] != [0; 2]
        && block[12..16] != [0; 4]
        && block[12..16] != [255; 4]
    {
        return Uuid::new_v5(&Uuid::NAMESPACE_OID, &block[8..16]);
    }
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("drm:{}:{connector}", path.display()).as_bytes(),
    )
}

fn horizontal_bgr(order: SubPixel) -> Option<bool> {
    match order {
        SubPixel::HorizontalRgb => Some(false),
        SubPixel::HorizontalBgr => Some(true),
        _ => None, // Only horizontal RGB and BGR layouts support subpixel text.
    }
}

/// Only primary nodes opened through libseat implement the DRM traits.
pub struct DrmOutputCard(SeatDevice);
impl AsFd for DrmOutputCard {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl drm::Device for DrmOutputCard {}
impl control::Device for DrmOutputCard {}

/// Pre-Vulkan inventory. Preserve this lease through renderer destruction.
/// The current CRTC may be absent on a connected but inactive output.
pub struct DrmOutput {
    pub card: DrmOutputCard,
    pub session: Session,
    pub path: PathBuf,
    pub connector: connector::Info,
    pub crtc: Option<control::crtc::Handle>,
    current: Option<Timing>,
    uuid: Uuid,
    pub(crate) startup: Startup,
}

impl DrmOutput {
    pub fn discover(options: &KmsOptions) -> Result<Self> {
        let startup = Startup::start()?;
        options.validate()?;
        let session = Session::open()?;
        startup.mark("seat_active");
        for path in card_paths(session.name(), options.device.as_deref())? {
            let card = DrmOutputCard(session.open_device(&path)?);
            startup.mark("drm_open");
            let resources = card
                .resource_handles()
                .with_context(|| format!("DRM resources on {}", path.display()))?;
            for &handle in resources.connectors() {
                let info = card
                    .get_connector(handle, false)
                    .with_context(|| format!("connector {handle:?} on {}", path.display()))?;
                let name = info.to_string();
                if !matches_connector(&name, info.state(), options.connector.as_deref()) {
                    continue;
                }
                let crtc = info
                    .current_encoder()
                    .map(|e| card.get_encoder(e))
                    .transpose()
                    .with_context(|| format!("read {name} encoder"))?
                    .and_then(|e| e.crtc());
                let current = crtc
                    .map(|c| card.get_crtc(c))
                    .transpose()
                    .with_context(|| format!("read {name} CRTC"))?
                    .and_then(|c| c.mode())
                    .as_ref()
                    .map(timing);
                let uuid = display_uuid(&path, &name, edid(&card, handle).as_deref());
                ensure!(
                    !info.modes().is_empty(),
                    "{} {name} has no DRM modes",
                    path.display()
                );
                session.check_active()?;
                log::info!(
                    "DRM {} connector={name} crtc={crtc:?} current={current:?}",
                    path.display()
                );
                startup.mark("connector_ready");
                return Ok(Self {
                    card,
                    session,
                    path,
                    connector: info,
                    crtc,
                    current,
                    uuid,
                    startup,
                });
            }
        }
        bail!(
            "no connected DRM output for device {:?}, connector {:?}",
            options.device,
            options.connector
        )
    }

    /// Raw-window-handle needs an actual DRM object ID. Resolve lazily
    /// because the connector may have no CRTC until Mesa's first modeset.
    pub(crate) fn primary_plane(&self) -> Option<control::plane::Handle> {
        let card = &self.card;
        drm::Device::set_client_capability(card, drm::ClientCapability::UniversalPlanes, true)
            .ok()?;
        let connector = card.get_connector(self.connector.handle(), false).ok()?;
        let crtc = card
            .get_encoder(connector.current_encoder()?)
            .ok()?
            .crtc()?;
        card.plane_handles().ok()?.into_iter().find(|&handle| {
            card.get_plane(handle)
                .is_ok_and(|plane| plane.crtc() == Some(crtc))
                && card.get_properties(handle).is_ok_and(|props| {
                    props.iter().any(|(&prop, &value)| {
                        card.get_property(prop).is_ok_and(|info| {
                            info.name().to_bytes() == b"type"
                                && value == u64::from(drm_ffi::DRM_PLANE_TYPE_PRIMARY)
                        })
                    })
                })
        })
    }

    /// Supply the exact mode list from the matched Vulkan display on wgpu's
    /// own instance. Match indices refer to the original connector and VK lists.
    pub fn select(
        &self,
        vulkan: &[Timing],
        choice: ModeChoice,
        scale: ScaleChoice,
    ) -> Result<(KmsDisplay, Match)> {
        let matched = match_modes(self.connector.modes(), self.current, vulkan, choice)
            .with_context(|| {
                format!(
                    "{} {} no exact DRM/Vulkan intersection for {choice:?}",
                    self.path.display(),
                    self.connector
                )
            })?;
        let timing = vulkan[matched.vulkan];
        let scale = scale.resolve(timing, self.connector.size())?;
        log::info!(
            "{} {} selected {timing:?} ({}) scale={scale}",
            self.path.display(),
            self.connector,
            matched.reason
        );
        Ok((
            KmsDisplay {
                id: u64::from(u32::from(self.connector.handle())).into(),
                uuid: self.uuid,
                timing,
                scale,
                bgr: horizontal_bgr(self.connector.subpixel()),
            },
            matched,
        ))
    }
}

fn match_modes(
    modes: &[Mode],
    current: Option<Timing>,
    vulkan: &[Timing],
    choice: ModeChoice,
) -> Option<Match> {
    let candidates = modes.iter().map(|mode| {
        let timing = timing(mode);
        Candidate {
            timing,
            current: current == Some(timing),
            preferred: mode.mode_type().contains(ModeTypeFlags::PREFERRED),
        }
    });
    select_mode(candidates, vulkan, choice)
}

fn matches_connector(name: &str, state: connector::State, requested: Option<&str>) -> bool {
    state == connector::State::Connected && requested.is_none_or(|s| s == name)
}

/// Snapshot from an exact DRM/Vulkan match. Contains no fd or renderer.
#[derive(Debug)]
pub struct KmsDisplay {
    id: DisplayId,
    uuid: Uuid,
    pub(crate) timing: Timing,
    pub(crate) scale: f32,
    pub(crate) bgr: Option<bool>,
}

impl PlatformDisplay for KmsDisplay {
    fn id(&self) -> DisplayId {
        self.id
    }
    fn uuid(&self) -> Result<Uuid> {
        Ok(self.uuid)
    }
    fn bounds(&self) -> Bounds<Pixels> {
        Bounds::new(
            Default::default(),
            size(
                px(self.timing.width as f32 / self.scale),
                px(self.timing.height as f32 / self.scale),
            ),
        )
    }
    fn refresh_interval(&self) -> Option<Duration> {
        Some(Duration::from_secs_f64(
            1000. / f64::from(self.timing.refresh_mhz),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODE: Timing = Timing {
        width: 1920,
        height: 1080,
        refresh_mhz: 59940,
    };

    #[test]
    fn exact_vulkan_indices_preserve_hal_refresh_and_current_priority() {
        let raw = drm_ffi::drm_mode_modeinfo {
            hdisplay: 1920,
            vdisplay: 1080,
            htotal: 2200,
            vtotal: 1125,
            clock: 148352,
            vscan: 2,
            ..Default::default()
        };
        let drm = [
            Mode::from(drm_ffi::drm_mode_modeinfo {
                clock: 148500,
                type_: ModeTypeFlags::PREFERRED.bits(),
                ..raw
            }),
            Mode::from(raw),
        ];
        assert_eq!(timing(&drm[1]), MODE);
        let vk = [
            MODE,
            Timing {
                refresh_mhz: 60000,
                ..MODE
            },
        ];
        let pick = |vulkan: &[Timing], choice| match_modes(&drm, Some(MODE), vulkan, choice);
        let current = pick(&vk, ModeChoice::Auto).unwrap();
        assert_eq!((current.drm, current.vulkan), (1, 0));
        assert_eq!(pick(&vk[1..], ModeChoice::Auto).unwrap().drm, 0);
        let exact = ModeChoice::Exact {
            w: 1920,
            h: 1080,
            mhz: 59940,
        };
        assert_eq!(pick(&vk[1..], exact), None);
        assert_eq!(pick(&[], ModeChoice::Auto), None);
        assert_eq!(
            timing(&Mode::from(drm_ffi::drm_mode_modeinfo::default())).refresh_mhz,
            0
        );
    }

    #[test]
    fn only_matching_connected_primary_outputs() {
        assert_eq!(card_index(Path::new("/dev/dri/card12")), Some(12));
        for path in [
            "/dev/dri/card",
            "/dev/dri/card1-DP-1",
            "/dev/dri/renderD128",
        ] {
            assert_eq!(card_index(Path::new(path)), None);
        }
        use connector::State::*;
        let ports = [
            ("DP-1", Disconnected),
            ("HDMI-A-1", Connected),
            ("DP-2", Connected),
        ];
        let pick = |name| {
            ports
                .iter()
                .position(|&(n, s)| matches_connector(n, s, name))
        };
        assert_eq!(pick(None), Some(1));
        assert_eq!(pick(Some("DP-1")), None);
        assert_eq!(pick(Some("DP-2")), Some(2));
    }

    #[test]
    fn geometry_and_fractional_refresh() {
        let scale = ScaleChoice::FromPhysicalSize { reference_dpi: 96. };
        for mm in [None, Some((0, 1)), Some((1, 1)), Some((300, 300))] {
            assert_eq!(scale.resolve(MODE, mm).unwrap(), 1.);
        }
        assert!((scale.resolve(MODE, Some((254, 143))).unwrap() - 2.).abs() < 0.002);
        let display = KmsDisplay {
            id: 42.into(),
            uuid: Uuid::nil(),
            timing: MODE,
            scale: 2.,
            bgr: None,
        };
        assert_eq!(display.bounds().size, size(px(960.), px(540.)));
        assert_eq!(display.refresh_interval().unwrap().as_nanos(), 16_683_350);
        assert_eq!(display.id(), 42.into());
    }

    #[test]
    fn only_horizontal_subpixels_are_usable() {
        assert_eq!(horizontal_bgr(SubPixel::HorizontalBgr), Some(true));
        assert_eq!(horizontal_bgr(SubPixel::HorizontalRgb), Some(false));
        for order in [
            SubPixel::None,
            SubPixel::Unknown,
            SubPixel::VerticalRgb,
            SubPixel::VerticalBgr,
        ] {
            assert_eq!(horizontal_bgr(order), None);
        }
    }

    #[test]
    fn edid_identity_survives_connector_change_only_with_valid_serial() {
        let mut block = [0u8; 128];
        block[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
        block[8..16].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        block[127] = block.iter().copied().fold(0u8, u8::wrapping_sub);
        let id = |name, bytes| display_uuid(Path::new("/dev/dri/card0"), name, bytes);
        assert_eq!(id("DP-1", Some(&block)), id("DP-2", Some(&block)));
        assert_ne!(id("DP-1", None), id("DP-2", None));
        let invalid = [0; 128];
        assert_eq!(id("DP-1", Some(&invalid)), id("DP-1", None));
    }
}
