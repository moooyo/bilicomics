use std::str::FromStr;

use kindle_hw::profile::DeviceProfile as HwProfile;

/// A design profile and native framebuffer expectation, not a hardware compatibility claim.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DeviceProfile {
    Paperwhite5,
    #[default]
    Paperwhite6,
    Scribe,
    Scribe2025,
    Scribe2025NoFrontlight,
}

impl DeviceProfile {
    pub const fn from_hw(profile: HwProfile) -> Self {
        match profile {
            HwProfile::Paperwhite5 => Self::Paperwhite5,
            HwProfile::Paperwhite6 => Self::Paperwhite6,
            HwProfile::Scribe | HwProfile::Scribe2 => Self::Scribe,
            HwProfile::Scribe3 => Self::Scribe2025,
            HwProfile::Scribe3NoFrontlight => Self::Scribe2025NoFrontlight,
        }
    }

    pub const fn to_hw(self) -> HwProfile {
        match self {
            Self::Paperwhite5 => HwProfile::Paperwhite5,
            Self::Paperwhite6 => HwProfile::Paperwhite6,
            Self::Scribe => HwProfile::Scribe,
            Self::Scribe2025 => HwProfile::Scribe3,
            Self::Scribe2025NoFrontlight => HwProfile::Scribe3NoFrontlight,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(Self::from_hw(HwProfile::parse(value)?))
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::Paperwhite5 => HwProfile::Paperwhite5.id(),
            Self::Paperwhite6 => HwProfile::Paperwhite6.id(),
            Self::Scribe => HwProfile::Scribe.id(),
            Self::Scribe2025 => "scribe2025",
            Self::Scribe2025NoFrontlight => HwProfile::Scribe3NoFrontlight.id(),
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Paperwhite5 => HwProfile::Paperwhite5.name(),
            Self::Paperwhite6 => HwProfile::Paperwhite6.name(),
            Self::Scribe => "Kindle Scribe (2022 / 2024)",
            Self::Scribe2025 => HwProfile::Scribe3.name(),
            Self::Scribe2025NoFrontlight => HwProfile::Scribe3NoFrontlight.name(),
        }
    }

    /// Desktop design canvas in logical pixels; not necessarily half the native framebuffer.
    pub const fn logical_size(self) -> (u32, u32) {
        self.to_hw().portrait_logical_size()
    }

    /// Expected visible framebuffer in pixels, independent of the reference artwork.
    pub const fn native_framebuffer_size(self) -> (u32, u32) {
        self.to_hw().native_framebuffer_size()
    }

    pub const fn is_scribe(self) -> bool {
        self.to_hw().is_scribe()
    }
}

impl FromStr for DeviceProfile {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or(
            "unknown device profile; use pw5, pw6, scribe, scribe2025, or scribe3-nofrontlight",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_framebuffers_do_not_inherit_desktop_design_sizes() {
        for (profile, design, native, scribe) in [
            (DeviceProfile::Paperwhite5, (618, 824), (1236, 1648), false),
            (DeviceProfile::Paperwhite6, (636, 848), (1272, 1696), false),
            (DeviceProfile::Scribe, (930, 1240), (1860, 2480), true),
            (DeviceProfile::Scribe2025, (990, 1320), (1980, 2640), true),
            (
                DeviceProfile::Scribe2025NoFrontlight,
                (990, 1320),
                (1980, 2640),
                true,
            ),
        ] {
            assert_eq!(profile.logical_size(), design);
            assert_eq!(profile.native_framebuffer_size(), native);
            assert_eq!(profile.is_scribe(), scribe);
        }
    }

    #[test]
    fn scribe3_nofrontlight_preserves_hardware_profile_and_disables_frontlight() {
        let parsed = DeviceProfile::parse("scribe3-nofrontlight");
        assert_eq!(parsed, Some(DeviceProfile::Scribe2025NoFrontlight));
        assert_eq!(
            DeviceProfile::from_hw(HwProfile::Scribe3NoFrontlight),
            DeviceProfile::Scribe2025NoFrontlight
        );
        let hw = DeviceProfile::Scribe2025NoFrontlight.to_hw();
        assert_eq!(hw, HwProfile::Scribe3NoFrontlight);
        assert!(!hw.has_frontlight());
        assert!(!hw.has_warmth());
        assert!(hw.is_scribe());
    }

    #[test]
    fn unknown_profiles_are_not_silently_assumed_compatible() {
        assert!(DeviceProfile::parse("colorsoft").is_none());
        assert!(DeviceProfile::parse("unknown").is_none());
    }
}
