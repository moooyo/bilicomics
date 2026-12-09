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
}

impl DeviceProfile {
    pub const fn to_hw(self) -> HwProfile {
        match self {
            Self::Paperwhite5 => HwProfile::Paperwhite5,
            Self::Paperwhite6 => HwProfile::Paperwhite6,
            Self::Scribe => HwProfile::Scribe,
            Self::Scribe2025 => HwProfile::Scribe3,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match HwProfile::parse(value)? {
            HwProfile::Paperwhite5 => Some(Self::Paperwhite5),
            HwProfile::Paperwhite6 => Some(Self::Paperwhite6),
            HwProfile::Scribe | HwProfile::Scribe2 => Some(Self::Scribe),
            HwProfile::Scribe3 => Some(Self::Scribe2025),
            HwProfile::Scribe3NoFrontlight => None,
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::Paperwhite5 => HwProfile::Paperwhite5.id(),
            Self::Paperwhite6 => HwProfile::Paperwhite6.id(),
            Self::Scribe => HwProfile::Scribe.id(),
            Self::Scribe2025 => "scribe2025",
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Paperwhite5 => HwProfile::Paperwhite5.name(),
            Self::Paperwhite6 => HwProfile::Paperwhite6.name(),
            Self::Scribe => "Kindle Scribe (2022 / 2024)",
            Self::Scribe2025 => HwProfile::Scribe3.name(),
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
        Self::parse(value).ok_or("unknown device profile; use pw5, pw6, scribe, or scribe2025")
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
        ] {
            assert_eq!(profile.logical_size(), design);
            assert_eq!(profile.native_framebuffer_size(), native);
            assert_eq!(profile.is_scribe(), scribe);
        }
    }

    #[test]
    fn unknown_profiles_are_not_silently_assumed_compatible() {
        assert!(DeviceProfile::parse("colorsoft").is_none());
        assert!(DeviceProfile::parse("unknown").is_none());
    }
}
