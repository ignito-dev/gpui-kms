//! Shared, driver-independent policy. The returned indices refer to the original
//! inventories, so the caller can use the exact Vulkan handle that matched.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModeChoice {
    /// Prefer the current mode, then a preferred mode, then the largest shared mode.
    #[default]
    Auto,
    /// Require a specific pixel size and refresh rate in millihertz (60 Hz = 60_000).
    Exact { w: u32, h: u32, mhz: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Timing {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Candidate {
    pub timing: Timing,
    pub current: bool,
    pub preferred: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Match {
    pub drm: usize,
    pub vulkan: usize,
    pub reason: &'static str,
}

pub fn select_mode(
    drm: impl IntoIterator<Item = Candidate>,
    vulkan: &[Timing],
    choice: ModeChoice,
) -> Option<Match> {
    drm.into_iter()
        .enumerate()
        .filter_map(|(drm, mode)| {
            let Timing {
                width,
                height,
                refresh_mhz,
            } = mode.timing;
            if width == 0 || height == 0 || refresh_mhz == 0 {
                return None;
            }
            let reason = match choice {
                ModeChoice::Exact { w, h, mhz } if (w, h, mhz) == (width, height, refresh_mhz) => {
                    "exact request"
                }
                ModeChoice::Exact { .. } => return None,
                ModeChoice::Auto if mode.current => "current mode",
                ModeChoice::Auto if mode.preferred => "preferred mode (no common current mode)",
                ModeChoice::Auto => "largest common mode (no common current or preferred mode)",
            };
            let vulkan = vulkan.iter().position(|timing| *timing == mode.timing)?;
            let rank = (
                mode.current,
                mode.preferred,
                u64::from(width) * u64::from(height),
                refresh_mhz,
                width,
            );
            Some((
                rank,
                Match {
                    drm,
                    vulkan,
                    reason,
                },
            ))
        })
        .max_by_key(|(rank, _)| *rank)
        .map(|(_, matched)| matched)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(width: u32, refresh_mhz: u32) -> Candidate {
        Candidate {
            timing: Timing {
                width,
                height: 720,
                refresh_mhz,
            },
            current: false,
            preferred: false,
        }
    }

    #[test]
    fn rank_only_exact_intersections() {
        let current = Candidate {
            current: true,
            ..candidate(800, 59940)
        };
        let preferred = Candidate {
            preferred: true,
            ..candidate(1280, 60000)
        };
        let drm = [
            current,
            preferred,
            candidate(1600, 90000),
            candidate(1920, 59940),
            candidate(1920, 60000),
        ];
        let vk = [
            candidate(3840, 60000).timing,
            drm[3].timing,
            drm[2].timing,
            drm[4].timing,
            preferred.timing,
            current.timing,
        ];
        for (count, d, v) in [(6, 0, 5), (5, 1, 4), (4, 4, 3), (3, 3, 1)] {
            let picked = select_mode(drm, &vk[..count], ModeChoice::Auto).unwrap();
            assert_eq!((picked.drm, picked.vulkan), (d, v));
            assert_eq!(drm[picked.drm].timing, vk[picked.vulkan]);
        }
        assert_eq!(select_mode(drm, &vk[..1], ModeChoice::Auto), None);
        assert_eq!(
            select_mode([current], &[candidate(800, 59941).timing], ModeChoice::Auto),
            None
        );
    }

    #[test]
    fn exact_never_falls_back() {
        let drm = [
            Candidate {
                current: true,
                ..candidate(800, 60000)
            },
            candidate(1280, 59940),
        ];
        let vk = [drm[1].timing, drm[0].timing];
        let exact = |mhz| ModeChoice::Exact {
            w: 1280,
            h: 720,
            mhz,
        };
        assert_eq!(select_mode(drm, &vk, exact(59940)).unwrap().vulkan, 0);
        assert_eq!(select_mode(drm, &vk, exact(60000)), None);
        assert_eq!(select_mode(drm, &vk[1..], exact(59940)), None);
    }
}
