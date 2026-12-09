//! Zero-copy E-ink manga page, cover thumbnail, webtoon strip, double-spread,
//! and binary QR imaging pipeline backed directly by `kindle-comic-kit`
//! (`CoverThumbStore`, `ComicPrefetchPipeline`), `kindle-imaging` (`turbo-jpeg`,
//! `webp-luma`, `png-luma`, `triangle_q15`, `spatial_dither`,
//! `VerticalStripCompositor`, `DoubleSpreadComposer`, `preencode_native_gray`),
//! and `kindle_eink_ui::render_qr_image_gray8`.

use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use image::{ImageReader, Limits};
use kindle_comic_kit::{
    ComicPageDecoder, ComicPrefetchPipeline, CoverThumbConfig, CoverThumbStore, DecodedGrayPage,
    KPW6_RAM_BUDGET_BYTES, PrefetchPipelineConfig, PreparedComicPage, SCRIBE_RAM_BUDGET_BYTES,
    SpreadPair, VerticalStripState, ZoomPanState,
};
use kindle_eink_ui::{
    GrayImageRef, Rotation, SurfaceClass, SurfaceGeometry, render_qr_image_gray8,
};
use kindle_hw::epdc::FrameRenderSpec;
use kindle_imaging::{
    DoubleSpreadComposer, FitMode as ImagingFitMode, FitOptions, ImageAdmissionLimits,
    PixelBufferPool, PngDecodeError, SourceRect, SpreadOrder, TurboJpegError,
    VerticalStripCompositor, WebpDecodeError, apply_contrast_lut_inplace, apply_lut_inplace,
    apply_spatial_dither, apply_unsharp_mask_gray8, build_linear_contrast_lut,
    decode_png_direct_luma_with_cancel, decode_turbo_jpeg_gray_with_cancel,
    decode_webp_direct_luma_pooled, detect_content_crop_box, plan_image_fit, preencode_native_gray,
    preencode_output_dimensions, resize_gray_triangle_q15,
    resize_gray_triangle_q15_fused_into_canvas, validate_dimensions,
};

use crate::reader::{FitMode, SpatialDither};

const MAX_ENCODED_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_IMAGE_WIDTH: u32 = 16_384;
const MAX_IMAGE_HEIGHT: u32 = 16_384;
const MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;
const MAX_RAW_STRIP_CACHE_ENTRIES: usize = 6;

static DECODE_BUFFER_POOL: PixelBufferPool =
    PixelBufferPool::new(4, 32 * 1024 * 1024, 256 * 1024);

static NEXT_IMAGE_GENERATION: AtomicU64 = AtomicU64::new(1);

#[inline]
pub fn next_image_generation() -> u64 {
    NEXT_IMAGE_GENERATION.fetch_add(1, Ordering::Relaxed)
}

fn admission_limits() -> ImageAdmissionLimits {
    ImageAdmissionLimits {
        max_encoded_bytes: MAX_ENCODED_IMAGE_BYTES,
        max_width: MAX_IMAGE_WIDTH,
        max_height: MAX_IMAGE_HEIGHT,
        max_pixels: 32_000_000,
        max_decoded_bytes: MAX_DECODED_BYTES,
    }
}

/// Comic image-processing controls mirrored from `kindle_reader_kit::ComicControlState`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ComicImageOptions {
    pub smart_crop: bool,
    pub contrast: i32,
    pub gamma: f32,
    pub sharpen: f32,
}

impl Default for ComicImageOptions {
    fn default() -> Self {
        Self {
            smart_crop: false,
            contrast: 0,
            gamma: 1.0,
            sharpen: 0.0,
        }
    }
}

/// Decode a local JPEG, WebP, PNG, or GIF image file directly into tightly
/// packed 8-bit grayscale (`0 = black`, `255 = white`).
pub fn decode_image_to_gray8(path: &Path) -> Result<(Vec<u8>, u32, u32)> {
    let bytes = fs::read(path).with_context(|| format!("read image {}", path.display()))?;
    decode_bytes_to_gray8(&bytes)
}

/// Decode raw encoded image bytes into tightly packed 8-bit grayscale.
pub fn decode_bytes_to_gray8(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32)> {
    decode_bytes_to_gray8_with_cancel(bytes, || false)
}

pub fn decode_bytes_to_gray8_with_cancel(
    bytes: &[u8],
    is_cancelled: impl Fn() -> bool,
) -> Result<(Vec<u8>, u32, u32)> {
    if bytes.is_empty() || bytes.len() > MAX_ENCODED_IMAGE_BYTES {
        bail!("image byte length {} out of bounds", bytes.len());
    }
    if is_cancelled() {
        bail!("image decode cancelled");
    }
    let limits = admission_limits();

    // Fast path 1: JPEG via libjpeg-turbo direct luma with shared buffer pool.
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        match decode_turbo_jpeg_gray_with_cancel(
            bytes,
            limits,
            true,
            Some(&DECODE_BUFFER_POOL),
            &is_cancelled,
        ) {
            Ok((w, h, pixels)) => return Ok((pixels, w, h)),
            Err(TurboJpegError::Cancelled) => bail!("image decode cancelled"),
            Err(TurboJpegError::LimitExceeded(msg)) => bail!("{msg}"),
            Err(TurboJpegError::Unsupported | TurboJpegError::Invalid(_)) => {}
        }
    }

    // Fast path 2: WebP direct luma with shared buffer pool.
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        match decode_webp_direct_luma_pooled(
            bytes,
            limits.max_width as usize,
            limits.max_height as usize,
            limits.max_decoded_bytes,
            Some(&DECODE_BUFFER_POOL),
        ) {
            Ok(Some((w, h, pixels))) => return Ok((pixels, w, h)),
            Ok(None) => {}
            Err(err @ (WebpDecodeError::DimensionLimit | WebpDecodeError::AllocationLimit)) => {
                bail!("{err}")
            }
            Err(WebpDecodeError::Decode(_)) => {}
        }
    }

    // Fast path 3: PNG direct luma with shared buffer pool.
    if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        match decode_png_direct_luma_with_cancel(
            bytes,
            limits,
            Some(&DECODE_BUFFER_POOL),
            &is_cancelled,
        ) {
            Ok((w, h, pixels)) => return Ok((pixels, w, h)),
            Err(PngDecodeError::Cancelled) => bail!("image decode cancelled"),
            Err(PngDecodeError::LimitExceeded(msg)) => bail!("{msg}"),
            Err(PngDecodeError::Unsupported | PngDecodeError::Invalid(_)) => {}
        }
    }

    if is_cancelled() {
        bail!("image decode cancelled");
    }

    // General fallback (indexed/interlaced PNG, GIF, etc.) via `image` with strict
    // allocation and dimension limits so malformed inputs cannot OOM a 512 MiB Kindle.
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("recognize fallback image format")?;
    let mut img_limits = Limits::default();
    img_limits.max_image_width = Some(limits.max_width);
    img_limits.max_image_height = Some(limits.max_height);
    img_limits.max_alloc = Some(limits.max_decoded_bytes as u64);
    reader.limits(img_limits);
    let decoded = reader.decode().context("decode fallback image")?;
    let (w, h) = (decoded.width(), decoded.height());
    validate_dimensions(w, h, 1, &limits).map_err(|err| anyhow::anyhow!("{err}"))?;
    let gray = decoded.to_luma8();
    Ok((gray.into_raw(), w, h))
}

/// Decode, downscale via Q15 triangle filter, and Bayer8-dither a shelf cover
/// thumbnail into a [`GrayImageRef`] tagged as [`SurfaceClass::PhotoRaw`].
pub fn prepare_cover_thumb(
    path: &Path,
    max_w: u32,
    max_h: u32,
    generation: u64,
) -> Result<GrayImageRef> {
    let (src, sw, sh) = decode_image_to_gray8(path)?;
    let (dw, dh) = fit_dimensions(sw, sh, max_w.max(16), max_h.max(16), FitMode::Page);
    let mut resized = if dw == sw && dh == sh {
        src
    } else {
        resize_gray_triangle_q15(
            &src,
            sw,
            sh,
            SourceRect::full(sw, sh),
            dw,
            dh,
        )
        .map_err(|e| anyhow::anyhow!("cover resize failed: {e}"))?
    };
    apply_spatial_dither(
        &mut resized,
        dw as usize,
        dh as usize,
        kindle_imaging::SpatialDither::Bayer8,
    )
    .map_err(|e| anyhow::anyhow!("cover dither failed: {e}"))?;
    Ok(GrayImageRef::from_vec(
        resized,
        dw,
        dh,
        generation,
        SurfaceClass::PhotoRaw,
    ))
}

/// Pre-encode an upright canonical Gray8 canvas (`cw x ch`) into exact physical
/// framebuffer scanout order via `kindle_imaging::preencode_native_gray`.
#[allow(clippy::too_many_arguments)]
pub fn encode_preencoded_canvas(
    upright: &[u8],
    cw: u32,
    ch: u32,
    fb_width: u32,
    fb_height: u32,
    rotation: Rotation,
    inverted: bool,
    generation: u64,
    class: SurfaceClass,
) -> GrayImageRef {
    encode_preencoded_canvas_with_dark_mode(
        upright, cw, ch, fb_width, fb_height, rotation, inverted, false, generation, class,
    )
}

#[allow(clippy::too_many_arguments)]
fn encode_preencoded_canvas_with_dark_mode(
    upright: &[u8],
    cw: u32,
    ch: u32,
    fb_width: u32,
    fb_height: u32,
    rotation: Rotation,
    hw_inverted: bool,
    dark_mode: bool,
    generation: u64,
    class: SurfaceClass,
) -> GrayImageRef {
    let pixel_invert = hw_inverted ^ dark_mode;
    let native = preencode_native_gray(
        upright,
        cw,
        ch,
        rotation.degrees() as u16,
        pixel_invert,
        fb_width as usize,
    );
    let spec = FrameRenderSpec {
        width: fb_width,
        height: fb_height,
        rotation: rotation.degrees(),
        invert: hw_inverted,
        black_and_white: false,
    };
    GrayImageRef::from_preencoded(Arc::from(native), spec, generation, class)
}

/// Prepare a full-screen manga page pre-encoded into the exact native physical
/// framebuffer scanout layout (`FrameRenderSpec`), enabling zero-copy
/// `copy_from_slice` blits during manga page turns.
#[allow(clippy::too_many_arguments)]
pub fn prepare_manga_page(
    path: &Path,
    fb_width: u32,
    fb_height: u32,
    rotation: Rotation,
    inverted: bool,
    fit: FitMode,
    dither: SpatialDither,
    generation: u64,
) -> Result<GrayImageRef> {
    let (src, sw, sh) = decode_image_to_gray8(path)?;
    prepare_manga_page_from_luma(
        &src,
        sw,
        sh,
        fb_width,
        fb_height,
        rotation,
        inverted,
        fit,
        dither,
        generation,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn prepare_manga_page_from_luma(
    src: &[u8],
    sw: u32,
    sh: u32,
    fb_width: u32,
    fb_height: u32,
    rotation: Rotation,
    inverted: bool,
    fit: FitMode,
    dither: SpatialDither,
    generation: u64,
) -> Result<GrayImageRef> {
    let (cw, ch) = upright_canvas_size(fb_width, fb_height, rotation);
    let mut canvas = fit_luma_into_canvas(src, sw, sh, cw, ch, fit)?;
    apply_spatial_dither(&mut canvas, cw as usize, ch as usize, dither.to_imaging())
        .map_err(|e| anyhow::anyhow!("manga page dither failed: {e}"))?;
    Ok(encode_preencoded_canvas(
        &canvas,
        cw,
        ch,
        fb_width,
        fb_height,
        rotation,
        inverted,
        generation,
        SurfaceClass::PhotoRaw,
    ))
}

fn upright_canvas_size(fb_width: u32, fb_height: u32, rotation: Rotation) -> (u32, u32) {
    match rotation {
        Rotation::Deg0 | Rotation::Deg180 => (fb_width.max(1), fb_height.max(1)),
        Rotation::Deg90 | Rotation::Deg270 => (fb_height.max(1), fb_width.max(1)),
    }
}

fn fit_luma_into_canvas(
    src: &[u8],
    sw: u32,
    sh: u32,
    cw: u32,
    ch: u32,
    fit: FitMode,
) -> Result<Vec<u8>> {
    let mut canvas = vec![0xFFu8; (cw as usize) * (ch as usize)];
    let (crop, dst_w, dst_h) = plan_fit_crop(sw, sh, cw, ch, fit);
    let dst_x = ((cw.saturating_sub(dst_w)) / 2) as usize;
    let dst_y = ((ch.saturating_sub(dst_h)) / 2) as usize;
    let _ = resize_gray_triangle_q15_fused_into_canvas::<()>(
        src,
        sw,
        sh,
        crop,
        dst_w,
        dst_h,
        &mut canvas,
        cw as usize,
        dst_x,
        dst_y,
        None,
        || Ok(()),
        &|_row_idx, src_row, dst_row| {
            dst_row.copy_from_slice(src_row);
            0
        },
    )
    .map_err(|e| anyhow::anyhow!("manga page resize failed: {e:?}"))?;
    Ok(canvas)
}

/// Crop a `SourceRect` directly out of a Gray8 buffer without any scaling.
fn crop_gray8_rect(src: &[u8], sw: u32, sh: u32, crop: SourceRect) -> (Vec<u8>, u32, u32) {
    let x0 = crop.x.min(sw.saturating_sub(1)) as usize;
    let y0 = crop.y.min(sh.saturating_sub(1)) as usize;
    let cw = crop.width.max(1).min(sw.saturating_sub(crop.x)) as usize;
    let ch = crop.height.max(1).min(sh.saturating_sub(crop.y)) as usize;
    let stride = sw as usize;
    let mut out = vec![0u8; cw * ch];
    for row in 0..ch {
        let s_off = (y0 + row) * stride + x0;
        let d_off = row * cw;
        out[d_off..d_off + cw].copy_from_slice(&src[s_off..s_off + cw]);
    }
    (out, cw as u32, ch as u32)
}

/// Deterministic upright Gray8 synthetic manga page used when local page files
/// are absent or in offline demo/headless tests.
pub fn synthetic_manga_gray8(cw: u32, ch: u32, page_seed: usize) -> Vec<u8> {
    let w = cw.max(1) as usize;
    let h = ch.max(1) as usize;
    let mut canvas = vec![0xFFu8; w * h];
    let margin = (w / 18).max(16).min(w / 4);
    let gutter = (h / 40).max(12).min(h / 8);
    let mid_y = (h / 2 + ((page_seed % 5) * 20)).min(h.saturating_sub(margin + gutter + 16));

    let panels = [
        (margin, margin, w - margin, mid_y.saturating_sub(gutter)),
        (margin, mid_y + gutter, w - margin, h - margin),
    ];
    for (pidx, &(x0, y0, x1, y1)) in panels.iter().enumerate() {
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let base_tone = 155u8.saturating_sub(((page_seed * 17 + pidx * 31) % 90) as u8);
        for y in y0..y1 {
            let row = &mut canvas[y * w..(y + 1) * w];
            let on_h_border = y < y0 + 6 || y + 6 >= y1;
            for x in x0..x1 {
                let on_v_border = x < x0 + 6 || x + 6 >= x1;
                if on_h_border || on_v_border {
                    row[x] = 0x11;
                } else {
                    let wave = (((x / 16) ^ (y / 16)).wrapping_add(page_seed + pidx) & 0x1F) as u8;
                    row[x] = base_tone.saturating_add(wave * 2).min(242);
                }
            }
        }
    }
    canvas
}

/// Generate a crisp deterministic synthetic manga page pre-encoded for zero-copy
/// scanout when local files are absent or during isolated tests.
pub fn synthetic_manga_page(
    fb_width: u32,
    fb_height: u32,
    rotation: Rotation,
    inverted: bool,
    page_seed: usize,
    dither: SpatialDither,
) -> GrayImageRef {
    let (cw, ch) = upright_canvas_size(fb_width, fb_height, rotation);
    let mut canvas = synthetic_manga_gray8(cw, ch, page_seed);
    let _ = apply_spatial_dither(&mut canvas, cw as usize, ch as usize, dither.to_imaging());
    encode_preencoded_canvas(
        &canvas,
        cw,
        ch,
        fb_width,
        fb_height,
        rotation,
        inverted,
        next_image_generation(),
        SurfaceClass::PhotoRaw,
    )
}

/// Render a strict 0/255 binary QR code [`GrayImageRef`] via `qrcode` and
/// `kindle_eink_ui::render_qr_image_gray8` tagged as [`SurfaceClass::Binary`].
pub fn render_qr_image(
    payload: &str,
    module_px: u32,
    quiet_modules: u32,
    generation: u64,
) -> Result<GrayImageRef> {
    let code = qrcode::QrCode::new(payload.as_bytes()).context("encode QR code payload")?;
    let side = code.width() as u32;
    let modules: Vec<bool> = code
        .to_colors()
        .into_iter()
        .map(|c| matches!(c, qrcode::Color::Dark))
        .collect();
    render_qr_image_gray8(&modules, side, module_px.max(2), quiet_modules, generation)
        .map_err(|e| anyhow::anyhow!("render QR matrix failed: {e}"))
}

fn fit_dimensions(sw: u32, sh: u32, max_w: u32, max_h: u32, fit: FitMode) -> (u32, u32) {
    let sw = sw.max(1);
    let sh = sh.max(1);
    let mw = max_w.max(1);
    let mh = max_h.max(1);
    match fit {
        FitMode::Original => {
            if sw <= mw && sh <= mh {
                (sw, sh)
            } else {
                fit_contain(sw, sh, mw, mh)
            }
        }
        FitMode::Page => fit_contain(sw, sh, mw, mh),
        FitMode::Width => {
            let dh = ((u64::from(sh) * u64::from(mw)) / u64::from(sw)).max(1) as u32;
            (mw, dh.min(mh))
        }
        FitMode::Height => {
            let dw = ((u64::from(sw) * u64::from(mh)) / u64::from(sh)).max(1) as u32;
            (dw.min(mw), mh)
        }
    }
}

fn fit_contain(sw: u32, sh: u32, mw: u32, mh: u32) -> (u32, u32) {
    let lhs = u64::from(sw) * u64::from(mh);
    let rhs = u64::from(sh) * u64::from(mw);
    if lhs >= rhs {
        let dh = ((u64::from(sh) * u64::from(mw)) / u64::from(sw)).max(1) as u32;
        (mw, dh.min(mh))
    } else {
        let dw = ((u64::from(sw) * u64::from(mh)) / u64::from(sh)).max(1) as u32;
        (dw.min(mw), mh)
    }
}

fn plan_fit_crop(sw: u32, sh: u32, cw: u32, ch: u32, fit: FitMode) -> (SourceRect, u32, u32) {
    let sw = sw.max(1);
    let sh = sh.max(1);
    match fit {
        FitMode::Page | FitMode::Original => {
            let (dw, dh) = fit_dimensions(sw, sh, cw, ch, fit);
            (SourceRect::full(sw, sh), dw, dh)
        }
        FitMode::Width => {
            let scaled_h = ((u64::from(sh) * u64::from(cw)) / u64::from(sw)).max(1) as u32;
            if scaled_h <= ch {
                (SourceRect::full(sw, sh), cw, scaled_h)
            } else {
                let visible_sh = ((u64::from(ch) * u64::from(sw)) / u64::from(cw))
                    .clamp(1, u64::from(sh)) as u32;
                let crop_y = (sh.saturating_sub(visible_sh)) / 2;
                (
                    SourceRect {
                        x: 0,
                        y: crop_y,
                        width: sw,
                        height: visible_sh,
                    },
                    cw,
                    ch,
                )
            }
        }
        FitMode::Height => {
            let scaled_w = ((u64::from(sw) * u64::from(ch)) / u64::from(sh)).max(1) as u32;
            if scaled_w <= cw {
                (SourceRect::full(sw, sh), scaled_w, ch)
            } else {
                let visible_sw = ((u64::from(cw) * u64::from(sh)) / u64::from(ch))
                    .clamp(1, u64::from(sw)) as u32;
                let crop_x = (sw.saturating_sub(visible_sw)) / 2;
                (
                    SourceRect {
                        x: crop_x,
                        y: 0,
                        width: visible_sw,
                        height: sh,
                    },
                    cw,
                    ch,
                )
            }
        }
    }
}

/// Shared episode source snapshot consumed by the background `ComicPrefetchPipeline` thread.
#[derive(Clone, Debug)]
struct EpisodeSourceSnapshot {
    episode_id: String,
    page_paths: Vec<Option<PathBuf>>,
    fit: FitMode,
    canvas_w: u32,
    canvas_h: u32,
    comic_opts: ComicImageOptions,
    allow_synthetic_fallback: bool,
}

struct BiliPageDecoder {
    snapshot: RwLock<EpisodeSourceSnapshot>,
}

impl BiliPageDecoder {
    fn new(canvas_w: u32, canvas_h: u32, fit: FitMode, comic_opts: ComicImageOptions) -> Self {
        Self {
            snapshot: RwLock::new(EpisodeSourceSnapshot {
                episode_id: String::new(),
                page_paths: Vec::new(),
                fit,
                canvas_w: canvas_w.max(1),
                canvas_h: canvas_h.max(1),
                comic_opts,
                allow_synthetic_fallback: true,
            }),
        }
    }

    fn update_episode(
        &self,
        episode_id: &str,
        page_paths: Vec<Option<PathBuf>>,
        canvas_w: u32,
        canvas_h: u32,
        fit: FitMode,
        allow_synthetic_fallback: bool,
    ) {
        if let Ok(mut guard) = self.snapshot.write() {
            guard.episode_id = episode_id.to_owned();
            guard.page_paths = page_paths;
            guard.canvas_w = canvas_w.max(1);
            guard.canvas_h = canvas_h.max(1);
            guard.fit = fit;
            guard.allow_synthetic_fallback = allow_synthetic_fallback;
        }
    }

    fn set_page_path(&self, episode_id: &str, page_index: usize, path: PathBuf) {
        if let Ok(mut guard) = self.snapshot.write()
            && guard.episode_id == episode_id
        {
            if guard.page_paths.len() <= page_index {
                guard.page_paths.resize(page_index + 1, None);
            }
            guard.page_paths[page_index] = Some(path);
        }
    }

    fn has_source_or_fallback(&self, page_index: usize) -> bool {
        self.snapshot.read().map_or(false, |guard| {
            guard.allow_synthetic_fallback
                || guard
                    .page_paths
                    .get(page_index)
                    .and_then(Option::as_ref)
                    .is_some()
        })
    }

    /// Decode a page directly into its true native `(pixels, sw, sh)` dimensions
    /// (with optional linear contrast and unsharp-mask sharpen) WITHOUT any
    /// pre-scaling, for both `ComicPrefetchPipeline` and `VerticalStripCompositor`.
    fn decode_native_gray(
        &self,
        page_index: usize,
        cancelled: &AtomicBool,
    ) -> std::result::Result<DecodedGrayPage, String> {
        if cancelled.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        let snap = self
            .snapshot
            .read()
            .map_err(|_| "decoder lock poisoned".to_owned())?
            .clone();
        let path_opt = snap.page_paths.get(page_index).and_then(Option::as_ref);

        let (mut pixels, sw, sh) = if let Some(path) = path_opt
            && let Ok(bytes) = fs::read(path)
            && let Ok((src, sw, sh)) =
                decode_bytes_to_gray8_with_cancel(&bytes, || cancelled.load(Ordering::Acquire))
        {
            if cancelled.load(Ordering::Acquire) {
                return Err("cancelled".into());
            }
            (src, sw, sh)
        } else if snap.allow_synthetic_fallback {
            (
                synthetic_manga_gray8(snap.canvas_w, snap.canvas_h, page_index),
                snap.canvas_w,
                snap.canvas_h,
            )
        } else {
            return Err("online_page_pending".into());
        };

        if snap.comic_opts.contrast != 0 {
            let lut = build_linear_contrast_lut(snap.comic_opts.contrast);
            apply_lut_inplace(&mut pixels, &lut);
        }
        if snap.comic_opts.sharpen > 0.05 {
            apply_unsharp_mask_gray8(
                &mut pixels,
                sw as usize,
                sh as usize,
                snap.comic_opts.sharpen,
            );
        }
        if cancelled.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }

        Ok(DecodedGrayPage {
            width: sw,
            height: sh,
            pixels,
        })
    }
}

impl ComicPageDecoder for BiliPageDecoder {
    /// Returns decoded grayscale directly to `ComicPrefetchPipeline` WITHOUT
    /// pre-scaling to the viewport size (eliminating the legacy double 1:1 resize).
    /// `ComicPrefetchPipeline` performs border-crop, aspect-fit resize, gamma,
    /// spatial dither, viewport padding, rotation, dark mode, and native
    /// pre-encoding in a single clean pass.
    fn decode_gray(
        &self,
        page_index: usize,
        cancelled: &AtomicBool,
    ) -> std::result::Result<DecodedGrayPage, String> {
        let decoded = self.decode_native_gray(page_index, cancelled)?;
        let snap = self
            .snapshot
            .read()
            .map_err(|_| "decoder lock poisoned".to_owned())?
            .clone();

        // For FitMode::Width / FitMode::Height, slice the source window without scaling
        // so ComicPrefetchPipeline still executes only ONE resize pass.
        if matches!(snap.fit, FitMode::Width | FitMode::Height) {
            let (crop, _, _) = plan_fit_crop(
                decoded.width,
                decoded.height,
                snap.canvas_w,
                snap.canvas_h,
                snap.fit,
            );
            if crop.x != 0
                || crop.y != 0
                || crop.width != decoded.width
                || crop.height != decoded.height
            {
                let (cropped, cw, ch) =
                    crop_gray8_rect(&decoded.pixels, decoded.width, decoded.height, crop);
                return Ok(DecodedGrayPage {
                    width: cw,
                    height: ch,
                    pixels: cropped,
                });
            }
        }

        Ok(decoded)
    }
}

/// Single-page synchronous fallback preparation matching `ComicPrefetchPipeline`'s
/// exact output format, used ONLY when an already-cached placeholder slot must be
/// replaced incrementally without evicting cached neighbors.
fn prepare_single_page_direct(
    decoder: &BiliPageDecoder,
    page_index: usize,
    cfg: &PrefetchPipelineConfig,
) -> Option<PreparedComicPage> {
    let cancel = AtomicBool::new(false);
    let decoded = decoder.decode_gray(page_index, &cancel).ok()?;
    if decoded.width == 0 || decoded.height == 0 {
        return None;
    }

    let crop_box = if cfg.crop_borders {
        detect_content_crop_box(
            &decoded.pixels,
            decoded.width,
            decoded.height,
            cfg.white_threshold,
            cfg.crop_margin_px,
        )
    } else {
        (0, 0, decoded.width, decoded.height)
    };

    let plan = plan_image_fit(
        crop_box.2,
        crop_box.3,
        cfg.viewport_w,
        cfg.viewport_h,
        ImagingFitMode::Contain,
        FitOptions {
            allow_upscale: true,
        },
    )?;

    let crop = SourceRect {
        x: crop_box.0,
        y: crop_box.1,
        width: crop_box.2,
        height: crop_box.3,
    };
    let mut resized = resize_gray_triangle_q15(
        &decoded.pixels,
        decoded.width,
        decoded.height,
        crop,
        plan.dst_width,
        plan.dst_height,
    )
    .ok()?;
    apply_contrast_lut_inplace(&mut resized, cfg.black_point, cfg.white_point, cfg.gamma);
    apply_spatial_dither(
        &mut resized,
        plan.dst_width as usize,
        plan.dst_height as usize,
        cfg.dither,
    )
    .ok()?;

    let canonical_gray = if cfg.retain_canonical_gray {
        Some(Arc::from(resized.as_slice()))
    } else {
        None
    };

    let pixel_invert = cfg.invert_y8 ^ cfg.dark_mode;
    let (pre_src_w, pre_src_h, pre_src_buf) = if cfg.pad_to_viewport
        && cfg.viewport_w > 0
        && cfg.viewport_h > 0
        && (plan.dst_width != cfg.viewport_w || plan.dst_height != cfg.viewport_h)
    {
        let cw = cfg.viewport_w as usize;
        let ch = cfg.viewport_h as usize;
        let dw = plan.dst_width as usize;
        let dh = plan.dst_height as usize;
        let mut canvas = vec![0xFFu8; cw.checked_mul(ch)?];
        let ox = cw.saturating_sub(dw) / 2;
        let oy = ch.saturating_sub(dh) / 2;
        let copy_w = dw.min(cw.saturating_sub(ox));
        let copy_h = dh.min(ch.saturating_sub(oy));
        for row in 0..copy_h {
            let src_off = row * dw;
            let dst_off = (oy + row) * cw + ox;
            canvas[dst_off..dst_off + copy_w]
                .copy_from_slice(&resized[src_off..src_off + copy_w]);
        }
        (cfg.viewport_w, cfg.viewport_h, canvas)
    } else {
        (plan.dst_width, plan.dst_height, resized)
    };

    let (fb_w, fb_h) = preencode_output_dimensions(pre_src_w, pre_src_h, cfg.rotation_deg);
    let stride = cfg.dst_stride.max(fb_w as usize);
    let preencoded = preencode_native_gray(
        &pre_src_buf,
        pre_src_w,
        pre_src_h,
        cfg.rotation_deg,
        pixel_invert,
        stride,
    );
    if preencoded.is_empty() {
        return None;
    }

    let spec = FrameRenderSpec {
        width: fb_w,
        height: fb_h,
        rotation: u32::from(cfg.rotation_deg),
        invert: cfg.invert_y8,
        black_and_white: false,
    };
    let image = GrayImageRef::from_preencoded(
        Arc::from(preencoded),
        spec,
        next_image_generation(),
        SurfaceClass::PhotoRaw,
    );

    Some(PreparedComicPage {
        page_index,
        source_width: decoded.width,
        source_height: decoded.height,
        crop_box,
        display_width: plan.dst_width,
        display_height: plan.dst_height,
        image,
        canonical_gray,
    })
}

/// Bounded cover thumbnail store (`CoverThumbStore`) + prioritized background
/// manga prefetch pipeline (`ComicPrefetchPipeline`) + vertical strip &
/// double-spread compositors.
pub struct MangaImagePipeline {
    thumbs: Mutex<CoverThumbStore>,
    thumb_size: (u32, u32),
    decoder: Arc<BiliPageDecoder>,
    prefetch: Option<ComicPrefetchPipeline>,
    /// Incremental per-page replacements when an online page supersedes an
    /// already-cached placeholder without clearing cached neighbors.
    page_overrides: HashMap<usize, Arc<PreparedComicPage>>,
    /// Small bounded cache of unscaled raw Gray8 pages for `VerticalStripCompositor`.
    raw_strip_cache: HashMap<usize, (Arc<[u8]>, u32, u32)>,
    geom: SurfaceGeometry,
    fit: FitMode,
    dither: SpatialDither,
    dark_mode: bool,
    comic_opts: ComicImageOptions,
    is_scribe: bool,
    active_episode_id: String,
    active_total_pages: usize,
}

impl MangaImagePipeline {
    pub fn new(
        cover_thumb_dir: PathBuf,
        geom: SurfaceGeometry,
        fit: FitMode,
        dither: SpatialDither,
        dark_mode: bool,
        is_scribe: bool,
    ) -> Self {
        Self::new_with_options(
            cover_thumb_dir,
            geom,
            fit,
            dither,
            dark_mode,
            ComicImageOptions::default(),
            is_scribe,
        )
    }

    pub fn new_with_options(
        cover_thumb_dir: PathBuf,
        geom: SurfaceGeometry,
        fit: FitMode,
        dither: SpatialDither,
        dark_mode: bool,
        comic_opts: ComicImageOptions,
        is_scribe: bool,
    ) -> Self {
        let thumb_cfg = if is_scribe {
            CoverThumbConfig::for_scribe()
        } else {
            CoverThumbConfig::for_kpw6()
        };
        let thumb_size = if is_scribe { (360, 480) } else { (280, 360) };
        let (cw, ch) = upright_canvas_size(geom.fb_width, geom.fb_height, geom.rotation);
        let decoder = Arc::new(BiliPageDecoder::new(cw, ch, fit, comic_opts));
        Self {
            thumbs: Mutex::new(CoverThumbStore::new(cover_thumb_dir, thumb_cfg)),
            thumb_size,
            decoder,
            prefetch: None,
            page_overrides: HashMap::new(),
            raw_strip_cache: HashMap::new(),
            geom,
            fit,
            dither,
            dark_mode,
            comic_opts,
            is_scribe,
            active_episode_id: String::new(),
            active_total_pages: 0,
        }
    }

    fn build_prefetch_config(
        geom: SurfaceGeometry,
        dither: SpatialDither,
        dark_mode: bool,
        comic_opts: ComicImageOptions,
        is_scribe: bool,
    ) -> PrefetchPipelineConfig {
        let (cw, ch) = upright_canvas_size(geom.fb_width, geom.fb_height, geom.rotation);
        PrefetchPipelineConfig {
            viewport_w: cw,
            viewport_h: ch,
            rotation_deg: geom.rotation.degrees() as u16,
            invert_y8: geom.inverted_gray8,
            dark_mode,
            pad_to_viewport: true,
            dst_stride: geom.fb_width as usize,
            crop_borders: comic_opts.smart_crop,
            gamma: comic_opts.gamma,
            dither: dither.to_imaging(),
            ram_budget_bytes: if is_scribe {
                SCRIBE_RAM_BUDGET_BYTES
            } else {
                KPW6_RAM_BUDGET_BYTES
            },
            max_cached_pages: Some(12),
            retain_canonical_gray: true,
            ..if is_scribe {
                PrefetchPipelineConfig::for_scribe()
            } else {
                PrefetchPipelineConfig::for_kpw6()
            }
        }
    }

    fn ensure_prefetch(&mut self) -> &mut ComicPrefetchPipeline {
        if self.prefetch.is_none() {
            let cfg = Self::build_prefetch_config(
                self.geom,
                self.dither,
                self.dark_mode,
                self.comic_opts,
                self.is_scribe,
            );
            self.prefetch = Some(ComicPrefetchPipeline::new(Arc::clone(&self.decoder), cfg));
        }
        self.prefetch.as_mut().expect("prefetch initialized")
    }

    pub fn thumb_dimensions(&self) -> (u32, u32) {
        self.thumb_size
    }

    pub fn get_cover(&self, comic_id: &str) -> Option<GrayImageRef> {
        let (w, h) = self.thumb_size;
        self.thumbs.lock().ok()?.get(comic_id, w, h).ok().flatten()
    }

    pub fn cached_cover_count(&self) -> usize {
        self.thumbs.lock().map_or(0, |t| t.ram_entries())
    }

    /// Fast Frame #1 cover lookup: checks bounded RAM LRU + `.g8` disk cache
    /// via `CoverThumbStore` without decoding PNG/JPEG on the startup path.
    pub fn load_cached_cover_only(&self, comic_id: &str) -> Option<GrayImageRef> {
        self.get_cover(comic_id)
    }

    pub fn load_or_get_cover(&self, comic_id: &str, path: &Path) -> Option<GrayImageRef> {
        if let Some(existing) = self.load_cached_cover_only(comic_id) {
            return Some(existing);
        }
        let (src, sw, sh) = decode_image_to_gray8(path).ok()?;
        let (w, h) = self.thumb_size;
        self.thumbs
            .lock()
            .ok()?
            .prepare_and_put(
                comic_id,
                &src,
                sw,
                sh,
                w,
                h,
                kindle_imaging::SpatialDither::Bayer8,
            )
            .ok()
    }

    /// Bind the background `ComicPrefetchPipeline` to a chapter's page sources
    /// and immediately schedule `current > +1 > +2 > -1` prefetching.
    pub fn set_episode(
        &mut self,
        episode_id: &str,
        page_paths: Vec<Option<PathBuf>>,
        total_pages: usize,
        initial_page: usize,
    ) {
        self.set_episode_with_mode(episode_id, page_paths, total_pages, initial_page, true);
    }

    /// Bind an episode with explicit control over whether missing `None` pages
    /// synthesize fallback placeholders into the prefetch cache (`true` for
    /// offline/demo, `false` for online streaming so pending downloads never
    /// poison the prefetch LRU).
    pub fn set_episode_with_mode(
        &mut self,
        episode_id: &str,
        page_paths: Vec<Option<PathBuf>>,
        total_pages: usize,
        initial_page: usize,
        allow_synthetic_fallback: bool,
    ) {
        let (cw, ch) = upright_canvas_size(
            self.geom.fb_width,
            self.geom.fb_height,
            self.geom.rotation,
        );
        self.active_episode_id = episode_id.to_owned();
        self.active_total_pages = total_pages;
        self.page_overrides.clear();
        self.raw_strip_cache.clear();
        self.decoder.update_episode(
            episode_id,
            page_paths,
            cw,
            ch,
            self.fit,
            allow_synthetic_fallback,
        );
        let prefetch = self.ensure_prefetch();
        prefetch.clear();
        prefetch.set_current_page(initial_page, total_pages);
    }

    /// Incrementally register a newly downloaded online page file into the active
    /// episode WITHOUT evicting already-decoded neighbors from the prefetch cache.
    pub fn register_online_page(
        &mut self,
        episode_id: &str,
        page_index: usize,
        path: PathBuf,
        current_page: usize,
        total_pages: usize,
    ) {
        if self.active_episode_id != episode_id {
            return;
        }
        self.active_total_pages = total_pages;
        self.decoder.set_page_path(episode_id, page_index, path);
        self.raw_strip_cache.remove(&page_index);
        self.page_overrides.remove(&page_index);

        // If `page_index` was previously cached (e.g., as a placeholder), replace
        // ONLY this single page via `page_overrides` rather than clearing `prefetch`
        // and throwing away all warm neighbor pages.
        if self
            .prefetch
            .as_ref()
            .and_then(|p| p.get_cached(page_index))
            .is_some()
        {
            let cfg = Self::build_prefetch_config(
                self.geom,
                self.dither,
                self.dark_mode,
                self.comic_opts,
                self.is_scribe,
            );
            if let Some(prepared) = prepare_single_page_direct(&self.decoder, page_index, &cfg) {
                self.page_overrides.insert(page_index, Arc::new(prepared));
            }
        } else {
            // Re-target prefetch around `current_page`: already-cached neighbors
            // are preserved (promoted to MRU), and only newly uncached pages
            // (including `page_index` if within the active window) are decoded.
            self.ensure_prefetch()
                .set_current_page(current_page, total_pages);
        }
    }

    /// Reconfigure surface geometry, fit mode, spatial dithering, or dark mode,
    /// flushing stale pre-encoded pages and restarting prefetch around `current_page`.
    pub fn reconfigure(
        &mut self,
        geom: SurfaceGeometry,
        fit: FitMode,
        dither: SpatialDither,
        dark_mode: bool,
        current_page: Option<(usize, usize)>,
    ) {
        self.reconfigure_with_options(
            geom,
            fit,
            dither,
            dark_mode,
            self.comic_opts,
            current_page,
        );
    }

    /// Reconfigure geometry, fit, dither, dark mode, and comic image controls
    /// (`smart_crop`, `contrast`, `gamma`, `sharpen`).
    pub fn reconfigure_with_options(
        &mut self,
        geom: SurfaceGeometry,
        fit: FitMode,
        dither: SpatialDither,
        dark_mode: bool,
        comic_opts: ComicImageOptions,
        current_page: Option<(usize, usize)>,
    ) {
        if self.geom == geom
            && self.fit == fit
            && self.dither == dither
            && self.dark_mode == dark_mode
            && self.comic_opts == comic_opts
        {
            return;
        }
        self.geom = geom;
        self.fit = fit;
        self.dither = dither;
        self.dark_mode = dark_mode;
        self.comic_opts = comic_opts;
        self.page_overrides.clear();
        self.raw_strip_cache.clear();
        let (cw, ch) = upright_canvas_size(geom.fb_width, geom.fb_height, geom.rotation);
        if let Ok(mut snap) = self.decoder.snapshot.write() {
            snap.canvas_w = cw;
            snap.canvas_h = ch;
            snap.fit = fit;
            snap.comic_opts = comic_opts;
        }
        if let Some(prefetch) = self.prefetch.as_mut() {
            let cfg = Self::build_prefetch_config(geom, dither, dark_mode, comic_opts, self.is_scribe);
            prefetch.reconfigure(cfg);
            if let Some((cur, total)) = current_page {
                prefetch.set_current_page(cur, total);
            }
        } else if let Some((cur, total)) = current_page {
            self.ensure_prefetch().set_current_page(cur, total);
        }
    }

    /// Update the active prefetch window (`current > +1 > +2 > -1`) on every page turn.
    pub fn notify_current_page(&self, page_index: usize, total_pages: usize) {
        if let Some(prefetch) = self.prefetch.as_ref() {
            prefetch.set_current_page(page_index, total_pages);
        }
    }

    /// Non-blocking cache probe indicating whether `page_index` is already warm.
    pub fn is_page_warm(&self, page_index: usize) -> bool {
        self.page_overrides.contains_key(&page_index)
            || self
                .prefetch
                .as_ref()
                .and_then(|p| p.get_cached(page_index))
                .is_some()
    }

    /// Retrieve the prepared page (instant RAM hit if prefetched; otherwise waits
    /// on the prioritized background worker) and schedules `current > +1 > +2 > -1`.
    /// Returns `(preencoded_image, prepared_page, was_warm_hit)`.
    pub fn acquire_page(
        &mut self,
        page_index: usize,
        total_pages: usize,
    ) -> (GrayImageRef, Option<Arc<PreparedComicPage>>, bool) {
        if let Some(hit) = self.page_overrides.get(&page_index).cloned() {
            self.ensure_prefetch().set_current_page(page_index, total_pages);
            let img = hit.image.clone();
            return (img, Some(hit), true);
        }
        if let Some(hit) = self.prefetch.as_ref().and_then(|p| p.get_cached(page_index)) {
            if let Some(p) = self.prefetch.as_ref() {
                p.set_current_page(page_index, total_pages);
            }
            let img = hit.image.clone();
            return (img, Some(hit), true);
        }
        let has_source = self.decoder.has_source_or_fallback(page_index);
        let ready = {
            let prefetch = self.ensure_prefetch();
            prefetch.set_current_page(page_index, total_pages);
            if has_source {
                prefetch.wait_for_page(page_index, Duration::from_secs(3))
            } else {
                None
            }
        };
        if let Some(ready) = ready {
            let img = ready.image.clone();
            return (img, Some(ready), false);
        }
        let (cw, ch) = upright_canvas_size(
            self.geom.fb_width,
            self.geom.fb_height,
            self.geom.rotation,
        );
        let mut canvas = synthetic_manga_gray8(cw, ch, page_index);
        let _ = apply_spatial_dither(&mut canvas, cw as usize, ch as usize, self.dither.to_imaging());
        let fallback = encode_preencoded_canvas_with_dark_mode(
            &canvas,
            cw,
            ch,
            self.geom.fb_width,
            self.geom.fb_height,
            self.geom.rotation,
            self.geom.inverted_gray8,
            self.dark_mode,
            next_image_generation(),
            SurfaceClass::PhotoRaw,
        );
        (fallback, None, false)
    }

    /// Render a zoomed/panned view of `prepared` directly into native physical
    /// framebuffer scanout order via `ZoomPanState::rerasterize_for_framebuffer`.
    pub fn render_zoomed_page(
        &self,
        prepared: &PreparedComicPage,
        zoom_pan: &ZoomPanState,
    ) -> Option<GrayImageRef> {
        let gray = prepared.canonical_gray.as_deref()?;
        let (cw, ch) = upright_canvas_size(
            self.geom.fb_width,
            self.geom.fb_height,
            self.geom.rotation,
        );
        let pixel_invert = self.geom.inverted_gray8 ^ self.dark_mode;
        let bytes = zoom_pan
            .rerasterize_for_framebuffer(
                gray,
                prepared.display_width,
                prepared.display_height,
                cw,
                ch,
                self.dither.to_imaging(),
                self.geom.rotation.degrees() as u16,
                pixel_invert,
                self.geom.fb_width as usize,
            )
            .ok()?;
        let spec = FrameRenderSpec {
            width: self.geom.fb_width,
            height: self.geom.fb_height,
            rotation: self.geom.rotation.degrees(),
            invert: self.geom.inverted_gray8,
            black_and_white: false,
        };
        Some(GrayImageRef::from_preencoded(
            Arc::from(bytes),
            spec,
            next_image_generation(),
            SurfaceClass::PhotoRaw,
        ))
    }

    /// Render a single manga panel box (`x, y, w, h`) from `prepared` zoomed to
    /// fill the viewport cleanly for `ReadingMode::PanelSplit`.
    pub fn render_panel_box(
        &self,
        prepared: &PreparedComicPage,
        panel_box: (u32, u32, u32, u32),
    ) -> Option<GrayImageRef> {
        let gray = prepared.canonical_gray.as_deref()?;
        let (cw, ch) = upright_canvas_size(
            self.geom.fb_width,
            self.geom.fb_height,
            self.geom.rotation,
        );
        let crop = SourceRect {
            x: panel_box.0.min(prepared.display_width.saturating_sub(1)),
            y: panel_box.1.min(prepared.display_height.saturating_sub(1)),
            width: panel_box.2.max(1).min(prepared.display_width),
            height: panel_box.3.max(1).min(prepared.display_height),
        };
        let (dw, dh) = fit_dimensions(crop.width, crop.height, cw, ch, FitMode::Page);
        let mut canvas = vec![0xFFu8; (cw as usize) * (ch as usize)];
        let dst_x = ((cw.saturating_sub(dw)) / 2) as usize;
        let dst_y = ((ch.saturating_sub(dh)) / 2) as usize;
        let _ = resize_gray_triangle_q15_fused_into_canvas::<()>(
            gray,
            prepared.display_width,
            prepared.display_height,
            crop,
            dw,
            dh,
            &mut canvas,
            cw as usize,
            dst_x,
            dst_y,
            None,
            || Ok(()),
            &|_row_idx, src_row, dst_row| {
                dst_row.copy_from_slice(src_row);
                0
            },
        )
        .ok()?;
        let _ = apply_spatial_dither(&mut canvas, cw as usize, ch as usize, self.dither.to_imaging());
        Some(encode_preencoded_canvas_with_dark_mode(
            &canvas,
            cw,
            ch,
            self.geom.fb_width,
            self.geom.fb_height,
            self.geom.rotation,
            self.geom.inverted_gray8,
            self.dark_mode,
            next_image_generation(),
            SurfaceClass::PhotoRaw,
        ))
    }

    fn load_raw_strip_tile(&mut self, page_index: usize) -> Option<(Arc<[u8]>, u32, u32)> {
        if let Some(hit) = self.raw_strip_cache.get(&page_index) {
            return Some(hit.clone());
        }
        let cancel = AtomicBool::new(false);
        let decoded = self.decoder.decode_native_gray(page_index, &cancel).ok()?;
        let entry: (Arc<[u8]>, u32, u32) = (
            Arc::from(decoded.pixels),
            decoded.width,
            decoded.height,
        );
        if self.raw_strip_cache.len() >= MAX_RAW_STRIP_CACHE_ENTRIES
            && let Some(&evict_key) = self
                .raw_strip_cache
                .keys()
                .max_by_key(|&&k| k.abs_diff(page_index))
        {
            self.raw_strip_cache.remove(&evict_key);
        }
        self.raw_strip_cache.insert(page_index, entry.clone());
        Some(entry)
    }

    /// Compose an explicit slice of raw Gray8 webtoon strip images via
    /// [`kindle_imaging::VerticalStripCompositor`], scaling each strip proportionally
    /// to `viewport_width` (never crushing tall strips into `viewport_height`) and
    /// slicing seamlessly across adjacent strip boundaries.
    ///
    /// Returns `(preencoded_viewport_frame, total_virtual_strip_height)`.
    pub fn compose_vertical_strip_tiles(
        &self,
        tiles: &[(Arc<[u8]>, u32, u32)],
        scroll_y: u32,
    ) -> Result<(GrayImageRef, u32)> {
        let (cw, ch) = upright_canvas_size(
            self.geom.fb_width,
            self.geom.fb_height,
            self.geom.rotation,
        );
        let mut comp = VerticalStripCompositor::new(cw).with_background(0xFF);
        for (pixels, w, h) in tiles {
            comp.push_image(Arc::clone(pixels), *w, *h)
                .map_err(|e| anyhow::anyhow!("push vertical strip tile failed: {e}"))?;
        }
        let total_height = comp.total_height().max(ch);
        let max_scroll = total_height.saturating_sub(ch);
        let clamped_y = scroll_y.min(max_scroll);
        let mut frame = comp
            .render_viewport(clamped_y, ch)
            .map_err(|e| anyhow::anyhow!("render vertical strip viewport failed: {e}"))?;
        let _ = apply_spatial_dither(&mut frame, cw as usize, ch as usize, self.dither.to_imaging());
        let img = encode_preencoded_canvas_with_dark_mode(
            &frame,
            cw,
            ch,
            self.geom.fb_width,
            self.geom.fb_height,
            self.geom.rotation,
            self.geom.inverted_gray8,
            self.dark_mode,
            next_image_generation(),
            SurfaceClass::PhotoRaw,
        );
        Ok((img, total_height))
    }

    /// Render a true aspect-preserving vertical webtoon strip window starting at
    /// `page_index` (and seamlessly stitching adjacent strip pages across tile
    /// seams) using [`kindle_imaging::VerticalStripCompositor`].
    ///
    /// Returns `(preencoded_viewport_frame, total_virtual_strip_height)`.
    pub fn render_vertical_strip_window(
        &mut self,
        page_index: usize,
        scroll_y: u32,
        total_pages: usize,
    ) -> Option<(GrayImageRef, u32)> {
        if total_pages == 0 || page_index >= total_pages {
            return None;
        }
        let end = (page_index + 3).min(total_pages);
        let mut tiles = Vec::with_capacity(end - page_index);
        for idx in page_index..end {
            if let Some(tile) = self.load_raw_strip_tile(idx) {
                tiles.push(tile);
            } else {
                break;
            }
        }
        if tiles.is_empty() {
            return None;
        }
        self.compose_vertical_strip_tiles(&tiles, scroll_y).ok()
    }

    /// Render a vertical slice of a webtoon strip for `ReadingMode::VerticalStrip`
    /// backed by [`kindle_imaging::VerticalStripCompositor`].
    pub fn render_vertical_slice(
        &mut self,
        page_index: usize,
        strip: &VerticalStripState,
        total_pages: usize,
    ) -> Option<(GrayImageRef, u32)> {
        let (off_y, _) = strip.visible_window();
        self.render_vertical_strip_window(page_index, off_y, total_pages)
    }

    /// Composite a `SpreadPair` (side-by-side portrait pages or solo wide spread)
    /// into a single pre-encoded physical scanout buffer via
    /// [`kindle_imaging::DoubleSpreadComposer`].
    pub fn render_double_spread(
        &mut self,
        spread: SpreadPair,
        total_pages: usize,
    ) -> GrayImageRef {
        match spread {
            SpreadPair::Single(page_idx) => self.acquire_page(page_idx, total_pages).0,
            SpreadPair::Pair {
                left,
                right,
                primary,
            } => {
                let (_, left_p, _) = self.acquire_page(left, total_pages);
                let (_, right_p, _) = self.acquire_page(right, total_pages);
                let (cw, ch) = upright_canvas_size(
                    self.geom.fb_width,
                    self.geom.fb_height,
                    self.geom.rotation,
                );
                let is_rtl = primary == right && left != right;
                let (first_opt, second_opt, order) = if is_rtl {
                    (right_p, left_p, SpreadOrder::Rtl)
                } else {
                    (left_p, right_p, SpreadOrder::Ltr)
                };
                let composer = DoubleSpreadComposer::new(order)
                    .with_gutter(4)
                    .with_background(0xFF);
                let composed = if let (Some(p1), Some(p2)) = (first_opt.as_ref(), second_opt.as_ref())
                    && let (Some(g1), Some(g2)) =
                        (p1.canonical_gray.as_deref(), p2.canonical_gray.as_deref())
                {
                    composer
                        .compose_pair(
                            (g1, p1.display_width, p1.display_height),
                            (g2, p2.display_width, p2.display_height),
                            cw,
                            ch,
                        )
                        .ok()
                } else {
                    None
                };

                let mut canvas = match composed {
                    Some(c) => c.pixels,
                    None => return self.acquire_page(primary, total_pages).0,
                };
                let _ = apply_spatial_dither(
                    &mut canvas,
                    cw as usize,
                    ch as usize,
                    self.dither.to_imaging(),
                );
                encode_preencoded_canvas_with_dark_mode(
                    &canvas,
                    cw,
                    ch,
                    self.geom.fb_width,
                    self.geom.fb_height,
                    self.geom.rotation,
                    self.geom.inverted_gray8,
                    self.dark_mode,
                    next_image_generation(),
                    SurfaceClass::PhotoRaw,
                )
            }
        }
    }

    /// Split a wide landscape spread into two portrait viewport halves in RTL or
    /// LTR reading order via [`kindle_imaging::DoubleSpreadComposer::split_wide_spread`].
    pub fn split_wide_spread_halves(
        &self,
        spread_gray: &[u8],
        sw: u32,
        sh: u32,
        order: SpreadOrder,
    ) -> Result<[GrayImageRef; 2]> {
        let (cw, ch) = upright_canvas_size(
            self.geom.fb_width,
            self.geom.fb_height,
            self.geom.rotation,
        );
        let composer = DoubleSpreadComposer::new(order).with_background(0xFF);
        let [mut first, mut second] = composer
            .split_wide_spread(spread_gray, sw, sh, cw, ch)
            .map_err(|e| anyhow::anyhow!("split wide spread failed: {e}"))?;
        let _ = apply_spatial_dither(
            &mut first.pixels,
            cw as usize,
            ch as usize,
            self.dither.to_imaging(),
        );
        let _ = apply_spatial_dither(
            &mut second.pixels,
            cw as usize,
            ch as usize,
            self.dither.to_imaging(),
        );
        let img0 = encode_preencoded_canvas_with_dark_mode(
            &first.pixels,
            cw,
            ch,
            self.geom.fb_width,
            self.geom.fb_height,
            self.geom.rotation,
            self.geom.inverted_gray8,
            self.dark_mode,
            next_image_generation(),
            SurfaceClass::PhotoRaw,
        );
        let img1 = encode_preencoded_canvas_with_dark_mode(
            &second.pixels,
            cw,
            ch,
            self.geom.fb_width,
            self.geom.fb_height,
            self.geom.rotation,
            self.geom.inverted_gray8,
            self.dark_mode,
            next_image_generation(),
            SurfaceClass::PhotoRaw,
        );
        Ok([img0, img1])
    }

    pub fn clear_pages(&mut self) {
        self.page_overrides.clear();
        self.raw_strip_cache.clear();
        if let Some(prefetch) = self.prefetch.as_ref() {
            prefetch.clear();
        }
    }

    pub fn clear_all(&mut self) {
        self.page_overrides.clear();
        self.raw_strip_cache.clear();
        if let Some(prefetch) = self.prefetch.as_ref() {
            prefetch.clear();
        }
        if let Ok(mut thumbs) = self.thumbs.lock() {
            thumbs.clear_ram();
        }
    }

    pub fn cached_page_count(&self) -> usize {
        self.prefetch.as_ref().map_or(0, |p| p.cached_page_count())
    }
}
