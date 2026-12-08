//! Lean comic reader settings, spatial dithering facade, and receipt-backed
//! grayscale source helpers.
//!
//! Full multi-mode comic rendering, background prefetching, border cropping,
//! double-spread pairing, panel splitting, and zoom/pan are now powered by
//! `kindle-comic-kit` and `kindle-imaging` inside `crate::eink_ui`.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use image::GrayImage;
use kindle_imaging::{
    SourceRect as ImagingSourceRect, apply_spatial_dither, resize_gray_triangle_q15,
};
use serde::{Deserialize, Serialize};

use crate::{
    domain::ImageIndex,
    image_integrity::{IntegrityError, ValidatedImage},
    performance::Span,
    store::PageReceipt,
};
pub use crate::performance::{StageMap, StageTotals};

pub(crate) mod resources;
pub(crate) use resources::ReaderResources;
mod spatial_dither;
pub use spatial_dither::SpatialDither;

pub const MAX_ENCODED_BYTES: u64 = crate::image_integrity::MAX_ENCODED_BYTES;
pub const MAX_SOURCE_PIXELS: u64 = crate::image_integrity::MAX_SOURCE_PIXELS;
pub const MAX_DECODE_ALLOCATION: u64 = crate::image_integrity::MAX_DECODE_ALLOCATION;
pub const MAX_VIEWPORT_PIXELS: u64 = 8_000_000;

#[derive(Debug, thiserror::Error)]
pub enum ReaderError {
    #[error("the episode descriptor is empty or invalid")]
    InvalidDescriptor,
    #[error("the viewport is invalid or exceeds the output budget")]
    InvalidViewport,
    #[error("the reading settings contain an invalid value")]
    InvalidSettings,
    #[error("image preparation failed: {0}")]
    Image(#[from] image::ImageError),
    #[error("spatial dithering failed: {0}")]
    SpatialDither(#[source] anyhow::Error),
    #[error("local image access failed: {0}")]
    Io(#[from] std::io::Error),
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

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
}

impl Viewport {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            scale_factor: 1.0,
        }
    }

    pub fn validate(&self) -> Result<()> {
        let pixels = u64::from(self.width).saturating_mul(u64::from(self.height));
        if self.width == 0
            || self.height == 0
            || pixels > MAX_VIEWPORT_PIXELS
            || !self.scale_factor.is_finite()
            || self.scale_factor <= 0.0
        {
            return Err(ReaderError::InvalidViewport);
        }
        Ok(())
    }
}

/// RGBA frame output used by viewport-geometry invariant tests.
#[derive(Clone, Debug)]
pub struct RenderedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Minimal geometry/fit facade backed by `kindle-imaging`.
#[derive(Clone, Debug)]
pub struct ReaderCore {
    pub settings: ReaderSettings,
}

impl ReaderCore {
    pub fn new(index: ImageIndex, settings: ReaderSettings) -> Result<Self> {
        if index.images.is_empty() {
            return Err(ReaderError::InvalidDescriptor);
        }
        settings.validate()?;
        Ok(Self { settings })
    }

    pub fn render(&mut self, path: &Path, viewport: Viewport) -> Result<RenderedFrame> {
        viewport.validate()?;
        let decoded = image::open(path)?.into_luma8();
        let (sw, sh) = decoded.dimensions();
        let (vw, vh) = (viewport.width, viewport.height);
        let (crop, dst_w, dst_h) = plan_fit_geometry(sw, sh, vw, vh, self.settings.fit);
        let mut resized = resize_gray_triangle_q15(
            decoded.as_raw(),
            sw,
            sh,
            crop,
            dst_w,
            dst_h,
        )
        .map_err(|e| ReaderError::SpatialDither(anyhow::anyhow!("{e}")))?;

        if let Some(dither) = self.settings.effective_spatial_dither()
            && dither != SpatialDither::Off
        {
            let _ = apply_spatial_dither(
                &mut resized,
                dst_w as usize,
                dst_h as usize,
                dither.to_imaging(),
            );
        }

        let mut canvas = vec![255u8; (vw as usize) * (vh as usize)];
        let left = (vw.saturating_sub(dst_w) / 2) as usize;
        let top = (vh.saturating_sub(dst_h) / 2) as usize;
        for y in 0..dst_h as usize {
            let src_off = y * (dst_w as usize);
            let dst_off = (top + y) * (vw as usize) + left;
            canvas[dst_off..dst_off + (dst_w as usize)]
                .copy_from_slice(&resized[src_off..src_off + (dst_w as usize)]);
        }

        let mut rgba = Vec::with_capacity(canvas.len() * 4);
        for luma in canvas {
            rgba.extend_from_slice(&[luma, luma, luma, 255]);
        }
        Ok(RenderedFrame {
            width: vw,
            height: vh,
            rgba,
        })
    }
}

fn plan_fit_geometry(
    sw: u32,
    sh: u32,
    vw: u32,
    vh: u32,
    fit: FitMode,
) -> (ImagingSourceRect, u32, u32) {
    let sw = sw.max(1);
    let sh = sh.max(1);
    match fit {
        FitMode::Original => {
            if sw <= vw && sh <= vh {
                (ImagingSourceRect::full(sw, sh), sw, sh)
            } else {
                let scale = (vw as f64 / sw as f64).min(vh as f64 / sh as f64);
                let dw = ((sw as f64 * scale).round() as u32).clamp(1, vw);
                let dh = ((sh as f64 * scale).round() as u32).clamp(1, vh);
                (ImagingSourceRect::full(sw, sh), dw, dh)
            }
        }
        FitMode::Page => (ImagingSourceRect::full(sw, sh), vw, vh),
        FitMode::Width => {
            let scaled_h = ((sh as f64 * vw as f64) / sw as f64).round() as u32;
            if scaled_h <= vh {
                (ImagingSourceRect::full(sw, sh), vw, scaled_h.max(1))
            } else {
                let vis_h = (((vh as f64) * (sw as f64)) / (vw as f64))
                    .round()
                    .clamp(1.0, sh as f64) as u32;
                let y = sh.saturating_sub(vis_h) / 2;
                (
                    ImagingSourceRect {
                        x: 0,
                        y,
                        width: sw,
                        height: vis_h,
                    },
                    vw,
                    vh,
                )
            }
        }
        FitMode::Height => {
            let scaled_w = ((sw as f64 * vh as f64) / sh as f64).round() as u32;
            if scaled_w <= vw {
                (ImagingSourceRect::full(sw, sh), scaled_w.max(1), vh)
            } else {
                let vis_w = (((vw as f64) * (sh as f64)) / (vh as f64))
                    .round()
                    .clamp(1.0, sw as f64) as u32;
                let x = sw.saturating_sub(vis_w) / 2;
                (
                    ImagingSourceRect {
                        x,
                        y: 0,
                        width: vis_w,
                        height: sh,
                    },
                    vw,
                    vh,
                )
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct ValidatedGraySource {
    proof: ValidatedImage,
    pixels: Arc<GrayImage>,
}

impl ValidatedGraySource {
    pub fn proof(&self) -> &ValidatedImage {
        &self.proof
    }

    pub fn pixels(&self) -> &Arc<GrayImage> {
        &self.pixels
    }
}

#[derive(Clone, Debug, Default)]
pub struct ReaderPreparationProfile {
    pub integrity_decode_us: u64,
    pub grayscale_us: u64,
    pub reused_sources: u32,
    pub stages: StageMap,
}

pub(crate) fn lookup_cached_receipt_source(
    receipt: &PageReceipt,
    mut profile: Option<&mut ReaderPreparationProfile>,
) -> Option<ValidatedGraySource> {
    let resources = ReaderResources::shared();
    let hit = resources
        .lookup_digest(&receipt.sha256)
        .filter(|(proof, _)| {
            proof.byte_len() == receipt.bytes
                && proof.width() == receipt.width
                && proof.height() == receipt.height
        })
        .map(|(proof, pixels)| ValidatedGraySource { proof, pixels });
    if hit.is_some()
        && let Some(profile) = profile.as_deref_mut()
    {
        profile.reused_sources = profile.reused_sources.saturating_add(1);
    }
    hit
}

pub(crate) fn decode_receipt_source_profiled(
    receipt: &PageReceipt,
    encoded: &[u8],
    cancelled: &AtomicBool,
    mut profile: Option<&mut ReaderPreparationProfile>,
) -> std::result::Result<Option<(ValidatedImage, ValidatedGraySource)>, IntegrityError> {
    let resources = ReaderResources::shared();
    let is_cancelled = || cancelled.load(Ordering::Acquire);
    if profile.is_some() && is_cancelled() {
        return Ok(None);
    }
    let started = profile.as_ref().map(|_| Span::start());
    let result = crate::image_integrity::decode_committed_local_image_cancellable_profiled(
        encoded,
        None,
        &is_cancelled,
        profile.as_deref_mut().map(|p| &mut p.stages),
    );
    if let (Some(p), Some(s)) = (profile.as_deref_mut(), started) {
        let ok = matches!(&result, Ok(Some(_)));
        let sample = s.finish();
        p.stages
            .entry("aggregate_integrity")
            .or_default()
            .record(sample, ok);
        if ok {
            p.integrity_decode_us = p.integrity_decode_us.saturating_add(sample.wall_us);
        }
    }
    let Some((format, extension, decoded)) = result.map_err(|error| {
        if error.kind == crate::image_integrity::IntegrityFailureKind::Corrupt {
            resources.remove_digest(&receipt.sha256);
        }
        error
    })?
    else {
        return Ok(None);
    };
    let proof = ValidatedImage::from_verified(
        decoded.width(),
        decoded.height(),
        format,
        extension,
        receipt.sha256.clone(),
        encoded.len() as u64,
    );
    let gs_started = profile.as_ref().map(|_| Span::start());
    let gray = Arc::new(decoded.into_luma8());
    resources.insert_source(&proof, Arc::clone(&gray));
    if let (Some(p), Some(s)) = (profile.as_deref_mut(), gs_started) {
        let ok = !is_cancelled();
        let sample = s.finish();
        p.stages.entry("grayscale").or_default().record(sample, ok);
        p.grayscale_us = p.grayscale_us.saturating_add(sample.wall_us);
    }
    if is_cancelled() {
        return Ok(None);
    }
    Ok(Some((
        proof.clone(),
        ValidatedGraySource {
            proof,
            pixels: gray,
        },
    )))
}
