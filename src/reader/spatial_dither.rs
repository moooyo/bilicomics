// SPDX-License-Identifier: GPL-3.0-or-later
// Adapted from the frozen AidokuForKindle spatial-dither handoff of 2026-11-16.
// Original input SHA-256: 182a692d45510bc862bbd6ff3780301600eba892559ac7f3893630e69fd27495.
// Source snapshot: 25df24627f3db1dc3a334b1af6f30246744e3fda9a679191e15711f43c4fde97.
// Source and complete license: docs/research/aidoku-spatial-dither-20261116/.

//! Versioned CPU quantization for an already resized and contrasted Gray8 image,
//! backed by `kindle_imaging::spatial_dither`.
//!
//! All modes emit the sixteen native codes without enabling Y4 or applying any
//! subsequent quantizer. Cancellation can leave modified pixels; the caller
//! must discard the entire candidate after an error rather than publishing it.

use anyhow::{Context, Result, anyhow};
use image::GrayImage;
use serde::{Deserialize, Serialize};

pub(crate) use kindle_imaging::spatial_dither::{
    BAYER8_THRESHOLDS, quantize_row_with_thresholds,
};
#[cfg(test)]
pub(crate) use kindle_imaging::spatial_dither::{BAYER8_TABLES, OFF_TABLE};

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

/// Apply one selected CPU method, without a caller cancellation source.
pub fn apply(image: &mut GrayImage, method: SpatialDither) -> Result<()> {
    apply_with_cancel(image, method, || Ok(()))
}

/// The caller owns cancellation and must reject every errored candidate.
/// Pixel processing checks cancellation within each 256-pixel work block.
pub(crate) fn apply_with_cancel(
    image: &mut GrayImage,
    method: SpatialDither,
    check: impl FnMut() -> Result<()>,
) -> Result<()> {
    let width = usize::try_from(image.width()).context("Dithering width exceeds the address space")?;
    let height = usize::try_from(image.height()).context("Dithering height exceeds the address space")?;
    let storage: &mut [u8] = image.as_mut();
    kindle_imaging::apply_spatial_dither_with_cancel(
        storage,
        width,
        height,
        method.to_imaging(),
        check,
    )
    .map_err(|err| match err {
        Ok(imaging_err) => anyhow!(imaging_err),
        Err(caller_err) => caller_err,
    })
}
