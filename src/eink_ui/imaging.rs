//! Zero-copy E-ink manga page, cover thumbnail, and binary QR imaging pipeline
//! backed directly by `kindle-imaging` (`turbo-jpeg`, `webp-luma`, `png-luma`,
//! `triangle_q15`, `spatial_dither`, `render_qr_matrix_gray8`) and pre-encoded
//! `FrameRenderSpec` physical framebuffer scanout buffers.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use kindle_eink_ui::{GrayImageRef, Rotation, SurfaceClass};
use kindle_hw::epdc::{FrameRenderSpec, encode_native_gray};
use kindle_imaging::{
    ImageAdmissionLimits, SourceRect, apply_spatial_dither, decode_png_direct_luma_with_cancel,
    decode_turbo_jpeg_gray_with_cancel, decode_webp_direct_luma, render_qr_matrix_gray8,
    resize_gray_triangle_q15, resize_gray_triangle_q15_fused_into_canvas,
};

use crate::reader::{FitMode, SpatialDither};

const MAX_ENCODED_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_IMAGE_WIDTH: u32 = 16_384;
const MAX_IMAGE_HEIGHT: u32 = 16_384;
const MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;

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

/// Decode a local JPEG, WebP, PNG, or GIF image file directly into tightly
/// packed 8-bit grayscale (`0 = black`, `255 = white`).
pub fn decode_image_to_gray8(path: &Path) -> Result<(Vec<u8>, u32, u32)> {
    let bytes = fs::read(path).with_context(|| format!("read image {}", path.display()))?;
    decode_bytes_to_gray8(&bytes)
}

/// Decode raw encoded image bytes into tightly packed 8-bit grayscale.
pub fn decode_bytes_to_gray8(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32)> {
    if bytes.is_empty() || bytes.len() > MAX_ENCODED_IMAGE_BYTES {
        bail!("image byte length {} out of bounds", bytes.len());
    }
    let limits = admission_limits();

    // Fast path 1: JPEG via libjpeg-turbo direct luma.
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        if let Ok((w, h, pixels)) =
            decode_turbo_jpeg_gray_with_cancel(bytes, limits, true, None, || false)
        {
            return Ok((pixels, w, h));
        }
    }

    // Fast path 2: WebP direct luma.
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        if let Ok(Some((w, h, pixels))) = decode_webp_direct_luma(
            bytes,
            limits.max_width as usize,
            limits.max_height as usize,
            limits.max_decoded_bytes,
        ) {
            return Ok((pixels, w, h));
        }
    }

    // Fast path 3: PNG direct luma.
    if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        if let Ok((w, h, pixels)) =
            decode_png_direct_luma_with_cancel(bytes, limits, None, || false)
        {
            return Ok((pixels, w, h));
        }
    }

    // General fallback (indexed/interlaced PNG, GIF, etc.) via `image`.
    let decoded = image::load_from_memory(bytes).context("decode fallback image")?;
    let gray = decoded.to_luma8();
    let (w, h) = gray.dimensions();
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
            SourceRect {
                x: 0,
                y: 0,
                width: sw,
                height: sh,
            },
            dw,
            dh,
        )
        .map_err(|e| anyhow::anyhow!("cover resize failed: {e}"))?
    };
    apply_spatial_dither(&mut resized, dw as usize, dh as usize, kindle_imaging::SpatialDither::Bayer8)
        .map_err(|e| anyhow::anyhow!("cover dither failed: {e}"))?;
    Ok(GrayImageRef::from_vec(
        resized,
        dw,
        dh,
        generation,
        SurfaceClass::PhotoRaw,
    ))
}

/// Prepare a full-screen manga page pre-encoded into the exact native physical
/// framebuffer scanout layout (`FrameRenderSpec`), enabling zero-copy
/// `copy_from_slice` blits during manga page turns!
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

/// Resize, center on white paper, spatially dither, and pre-encode a decoded
/// Gray8 manga page into native physical framebuffer order (`SurfaceClass::PhotoRaw`).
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
    let (canvas_w, canvas_h) = match rotation {
        Rotation::Deg0 | Rotation::Deg180 => (fb_width, fb_height),
        Rotation::Deg90 | Rotation::Deg270 => (fb_height, fb_width),
    };
    let cw = canvas_w.max(1);
    let ch = canvas_h.max(1);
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

/// Pre-encode an upright canonical Gray8 canvas (`cw x ch`) into exact physical
/// framebuffer scanout order matching `FrameRenderSpec` for zero-copy blitting.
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
    let fb_w = fb_width as usize;
    let fb_h = fb_height as usize;
    let mut native = vec![encode_native_gray(0xFF, inverted); fb_w * fb_h];

    match rotation {
        Rotation::Deg0 => {
            if !inverted {
                native.copy_from_slice(upright);
            } else {
                for (dst, &src) in native.iter_mut().zip(upright.iter()) {
                    *dst = !src;
                }
            }
        }
        Rotation::Deg90 => {
            for y in 0..ch as usize {
                let row = &upright[y * (cw as usize)..(y + 1) * (cw as usize)];
                let fx = fb_w - 1 - y;
                for (x, &luma) in row.iter().enumerate() {
                    native[x * fb_w + fx] = encode_native_gray(luma, inverted);
                }
            }
        }
        Rotation::Deg180 => {
            let total = fb_w * fb_h;
            for (idx, &luma) in upright.iter().enumerate() {
                native[total - 1 - idx] = encode_native_gray(luma, inverted);
            }
        }
        Rotation::Deg270 => {
            for y in 0..ch as usize {
                let row = &upright[y * (cw as usize)..(y + 1) * (cw as usize)];
                for (x, &luma) in row.iter().enumerate() {
                    let fy = fb_h - 1 - x;
                    native[fy * fb_w + y] = encode_native_gray(luma, inverted);
                }
            }
        }
    }

    let spec = FrameRenderSpec {
        width: fb_width,
        height: fb_height,
        rotation: rotation.degrees(),
        invert: inverted,
        black_and_white: false,
    };
    GrayImageRef::from_preencoded(Arc::from(native), spec, generation, class)
}

/// Generate a crisp deterministic synthetic manga page (with panel borders,
/// screentone halftones, and page index stripes) pre-encoded for zero-copy
/// scanout when local files are absent or during isolated tests.
pub fn synthetic_manga_page(
    fb_width: u32,
    fb_height: u32,
    rotation: Rotation,
    inverted: bool,
    page_seed: usize,
    dither: SpatialDither,
) -> GrayImageRef {
    let (cw, ch) = match rotation {
        Rotation::Deg0 | Rotation::Deg180 => (fb_width, fb_height),
        Rotation::Deg90 | Rotation::Deg270 => (fb_height, fb_width),
    };
    let w = cw as usize;
    let h = ch as usize;
    let mut canvas = vec![0xFFu8; w * h];
    let margin = (w / 18).max(16);
    let gutter = (h / 40).max(12);
    let mid_y = h / 2 + ((page_seed % 5) as usize) * 20;

    // Draw two crisp manga panels with subtle halftone tone gradients.
    let panels = [
        (margin, margin, w - margin, mid_y.saturating_sub(gutter)),
        (margin, mid_y + gutter, w - margin, h - margin),
    ];
    for (pidx, &(x0, y0, x1, y1)) in panels.iter().enumerate() {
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

    let _ = apply_spatial_dither(&mut canvas, w, h, dither.to_imaging());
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
/// `kindle_imaging::render_qr_matrix_gray8` tagged as [`SurfaceClass::Binary`].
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
    let (pixels, out_side) = render_qr_matrix_gray8(&modules, side, module_px.max(2), quiet_modules)
        .map_err(|e| anyhow::anyhow!("render QR matrix failed: {e}"))?;
    Ok(GrayImageRef::from_vec(
        pixels,
        out_side,
        out_side,
        generation,
        SurfaceClass::Binary,
    ))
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
            (
                SourceRect {
                    x: 0,
                    y: 0,
                    width: sw,
                    height: sh,
                },
                dw,
                dh,
            )
        }
        FitMode::Width => {
            let scaled_h = ((u64::from(sh) * u64::from(cw)) / u64::from(sw)).max(1) as u32;
            if scaled_h <= ch {
                (
                    SourceRect {
                        x: 0,
                        y: 0,
                        width: sw,
                        height: sh,
                    },
                    cw,
                    scaled_h,
                )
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
                (
                    SourceRect {
                        x: 0,
                        y: 0,
                        width: sw,
                        height: sh,
                    },
                    scaled_w,
                    ch,
                )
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

const COVER_THUMB_MAGIC: &[u8; 4] = b"KTHM";

fn cover_thumb_cache_path(
    dir: &Path,
    src_path: &Path,
    max_w: u32,
    max_h: u32,
) -> Option<std::path::PathBuf> {
    let meta = std::fs::metadata(src_path).ok()?;
    let len = meta.len();
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0u64, |d| d.as_secs());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let feed = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    feed(&mut hash, src_path.to_string_lossy().as_bytes());
    feed(&mut hash, &len.to_le_bytes());
    feed(&mut hash, &mtime_secs.to_le_bytes());
    feed(&mut hash, &max_w.to_le_bytes());
    feed(&mut hash, &max_h.to_le_bytes());
    Some(dir.join(format!("{hash:016x}_{max_w}x{max_h}.g8")))
}

fn read_cached_cover_thumb(path: &Path) -> Option<GrayImageRef> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() < 12 || &bytes[..4] != COVER_THUMB_MAGIC {
        return None;
    }
    let w = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let h = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let expected = (w as usize).checked_mul(h as usize)?;
    if w == 0 || h == 0 || bytes.len() != 12 + expected {
        return None;
    }
    Some(GrayImageRef::from_vec(
        bytes[12..].to_vec(),
        w,
        h,
        next_image_generation(),
        SurfaceClass::UiGray,
    ))
}

fn write_cached_cover_thumb(cache_path: &Path, img: &GrayImageRef) {
    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut buf = Vec::with_capacity(12 + img.pixels.len());
    buf.extend_from_slice(COVER_THUMB_MAGIC);
    buf.extend_from_slice(&img.width.to_le_bytes());
    buf.extend_from_slice(&img.height.to_le_bytes());
    buf.extend_from_slice(&img.pixels);
    let tmp = cache_path.with_extension("g8.tmp");
    if std::fs::write(&tmp, &buf).is_ok() {
        let _ = std::fs::rename(&tmp, cache_path);
    }
}

/// Bounded in-memory cache of cover thumbnails and pre-encoded manga pages.
#[derive(Default)]
pub struct MangaImagePipeline {
    covers: HashMap<String, GrayImageRef>,
    cover_thumb_dir: Option<std::path::PathBuf>,
    pages: HashMap<(String, usize, &'static str, SpatialDither, Rotation, bool), GrayImageRef>,
    page_order: std::collections::VecDeque<(String, usize, &'static str, SpatialDither, Rotation, bool)>,
    max_cached_pages: usize,
}

impl MangaImagePipeline {
    pub fn new(max_cached_pages: usize) -> Self {
        Self {
            covers: HashMap::new(),
            cover_thumb_dir: None,
            pages: HashMap::new(),
            page_order: std::collections::VecDeque::new(),
            max_cached_pages: max_cached_pages.max(4),
        }
    }

    pub fn with_cover_thumb_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.cover_thumb_dir = Some(dir);
        self
    }

    pub fn get_cover(&self, comic_id: &str) -> Option<GrayImageRef> {
        self.covers.get(comic_id).cloned()
    }

    pub fn cached_cover_count(&self) -> usize {
        self.covers.len()
    }

    /// Fast Frame #1 cover lookup: checks RAM and pre-resized `.g8` disk cache
    /// only, never running synchronous PNG/JPEG decoding on the startup path.
    pub fn load_cached_cover_only(
        &mut self,
        comic_id: &str,
        path: &Path,
        max_w: u32,
        max_h: u32,
    ) -> Option<GrayImageRef> {
        if let Some(existing) = self.covers.get(comic_id) {
            return Some(existing.clone());
        }
        let dir = self.cover_thumb_dir.as_deref()?;
        let cache_path = cover_thumb_cache_path(dir, path, max_w, max_h)?;
        let img = read_cached_cover_thumb(&cache_path)?;
        self.covers.insert(comic_id.to_owned(), img.clone());
        Some(img)
    }

    pub fn load_or_get_cover(
        &mut self,
        comic_id: &str,
        path: &Path,
        max_w: u32,
        max_h: u32,
    ) -> Option<GrayImageRef> {
        if let Some(existing) = self.load_cached_cover_only(comic_id, path, max_w, max_h) {
            return Some(existing);
        }
        let img = prepare_cover_thumb(path, max_w, max_h, next_image_generation()).ok()?;
        if let Some(dir) = self.cover_thumb_dir.as_deref()
            && let Some(cache_path) = cover_thumb_cache_path(dir, path, max_w, max_h)
        {
            write_cached_cover_thumb(&cache_path, &img);
        }
        self.covers.insert(comic_id.to_owned(), img.clone());
        Some(img)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn load_or_get_page(
        &mut self,
        episode_id: &str,
        page_index: usize,
        path: Option<&Path>,
        fb_width: u32,
        fb_height: u32,
        rotation: Rotation,
        inverted: bool,
        fit: FitMode,
        dither: SpatialDither,
    ) -> GrayImageRef {
        let key = (
            episode_id.to_owned(),
            page_index,
            fit.as_str(),
            dither,
            rotation,
            inverted,
        );
        if let Some(existing) = self.pages.get(&key) {
            return existing.clone();
        }
        while self.pages.len() >= self.max_cached_pages {
            if let Some(evicted) = self.page_order.pop_front() {
                self.pages.remove(&evicted);
            } else {
                self.pages.clear();
                break;
            }
        }
        let rendered = path
            .and_then(|p| {
                prepare_manga_page(
                    p,
                    fb_width,
                    fb_height,
                    rotation,
                    inverted,
                    fit,
                    dither,
                    next_image_generation(),
                )
                .ok()
            })
            .unwrap_or_else(|| {
                synthetic_manga_page(fb_width, fb_height, rotation, inverted, page_index, dither)
            });
        self.page_order.push_back(key.clone());
        self.pages.insert(key, rendered.clone());
        rendered
    }

    pub fn clear_pages(&mut self) {
        self.pages.clear();
        self.page_order.clear();
    }

    pub fn cached_page_count(&self) -> usize {
        self.pages.len()
    }
}
