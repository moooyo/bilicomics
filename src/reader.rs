//! Lean comic reader settings, spatial dithering facade, and shared pixel buffer pool.
//!
//! Full multi-mode comic rendering, background prefetching, border cropping,
//! double-spread pairing, panel splitting, and zoom/pan are powered by
//! `kindle-comic-kit` and `kindle-imaging` inside `crate::eink_ui`.

use serde::{Deserialize, Serialize};

pub(crate) mod resources;
mod spatial_dither;
pub use spatial_dither::SpatialDither;

#[derive(Debug, thiserror::Error)]
pub enum ReaderError {
    #[error("the reading settings contain an invalid value")]
    InvalidSettings,
}

pub type Result<T> = std::result::Result<T, ReaderError>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    #[default]
    Page,
    Panel,
    Strip,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FitMode {
    /// Keep small sources at native size and shrink larger ones to fit.
    Original,
    /// Stretch the selected source view across both viewport axes.
    #[default]
    Page,
    /// Use one height-derived scale and center any horizontal overflow.
    Height,
    /// Use one width-derived scale and center any vertical overflow.
    Width,
}

impl FitMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Page => "page",
            Self::Height => "height",
            Self::Width => "width",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "original" => Some(Self::Original),
            "page" => Some(Self::Page),
            "height" => Some(Self::Height),
            "width" => Some(Self::Width),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageDirection {
    #[default]
    LeftToRight,
    RightToLeft,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReaderSettings {
    pub mode: DisplayMode,
    pub fit: FitMode,
    pub direction: PageDirection,
    pub landscape_spread: bool,
    pub cover_alone: bool,
    pub dither: bool,
    pub hardware_dither: bool,
    pub spatial_dither: Option<SpatialDither>,
    pub fast_mode: bool,
    pub footer: bool,
    pub rotation: u16,
    pub zoom_ratio: f64,
}

impl Default for ReaderSettings {
    fn default() -> Self {
        Self {
            mode: DisplayMode::Page,
            fit: FitMode::Page,
            direction: PageDirection::LeftToRight,
            landscape_spread: true,
            cover_alone: true,
            dither: true,
            hardware_dither: false,
            spatial_dither: Some(SpatialDither::Bayer8),
            fast_mode: false,
            footer: true,
            rotation: 0,
            zoom_ratio: 1.0,
        }
    }
}

impl ReaderSettings {
    pub fn validate(&self) -> Result<()> {
        if !matches!(self.rotation, 0 | 90 | 180 | 270) {
            return Err(ReaderError::InvalidSettings);
        }
        if !self.zoom_ratio.is_finite() || self.zoom_ratio < 1.0 || self.zoom_ratio > 3.0 {
            return Err(ReaderError::InvalidSettings);
        }
        Ok(())
    }

    pub fn effective_spatial_dither(&self) -> Option<SpatialDither> {
        if self.fast_mode {
            return None;
        }
        if let Some(mode) = self.spatial_dither {
            if !self.dither && mode == SpatialDither::Bayer8 && !self.hardware_dither {
                return Some(SpatialDither::Off);
            }
            return Some(mode);
        }
        if self.hardware_dither {
            if self.dither {
                None
            } else {
                Some(SpatialDither::Off)
            }
        } else if self.dither {
            Some(SpatialDither::Bayer8)
        } else {
            Some(SpatialDither::Off)
        }
    }

    pub fn uses_hardware_dither(&self) -> bool {
        !self.fast_mode && self.spatial_dither.is_none() && self.dither && self.hardware_dither
    }
}
