//! Versioned CPU spatial dithering enum delegating to `kindle_imaging::SpatialDither`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpatialDither {
    #[serde(rename = "off")]
    Off,
    #[default]
    #[serde(rename = "bayer8_v1")]
    Bayer8,
    #[serde(rename = "floyd_steinberg_q8_v1")]
    FloydSteinberg,
}

impl SpatialDither {
    pub const fn to_imaging(self) -> kindle_imaging::SpatialDither {
        match self {
            Self::Off => kindle_imaging::SpatialDither::Off,
            Self::Bayer8 => kindle_imaging::SpatialDither::Bayer8,
            Self::FloydSteinberg => kindle_imaging::SpatialDither::FloydSteinberg,
        }
    }

    pub const fn key(self) -> &'static str {
        self.to_imaging().key()
    }

    pub const fn cache_key(self) -> &'static str {
        self.to_imaging().cache_key()
    }
}
