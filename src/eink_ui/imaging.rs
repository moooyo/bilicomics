//! Zero-copy E-ink manga page, cover thumbnail, and binary QR imaging pipeline
//! backed directly by `kindle-comic-kit` (`CoverThumbStore`, `ComicPrefetchPipeline`),
//! `kindle-imaging` (`turbo-jpeg`, `webp-luma`, `png-luma`, `triangle_q15`,
//! `spatial_dither`, `preencode_native_gray`), and `kindle_eink_ui::render_qr_image_gray8`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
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
    ImageAdmissionLimits, SourceRect, apply_spatial_dither, decode_png_direct_luma_with_cancel,
    decode_turbo_jpeg_gray_with_cancel, decode_webp_direct_luma, preencode_native_gray,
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

    // Fast path 1: JPEG via libjpeg-turbo direct luma.
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        if let Ok((w, h, pixels)) =
            decode_turbo_jpeg_gray_with_cancel(bytes, limits, true, None, &is_cancelled)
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
            decode_png_direct_luma_with_cancel(bytes, limits, None, &is_cancelled)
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
}

struct BiliPageDecoder {
    snapshot: RwLock<EpisodeSourceSnapshot>,
}

impl BiliPageDecoder {
    fn new(canvas_w: u32, canvas_h: u32, fit: FitMode) -> Self {
        Self {
            snapshot: RwLock::new(EpisodeSourceSnapshot {
                episode_id: String::new(),
                page_paths: Vec::new(),
                fit,
                canvas_w: canvas_w.max(1),
                canvas_h: canvas_h.max(1),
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
    ) {
        if let Ok(mut guard) = self.snapshot.write() {
            guard.episode_id = episode_id.to_owned();
            guard.page_paths = page_paths;
            guard.canvas_w = canvas_w.max(1);
            guard.canvas_h = canvas_h.max(1);
            guard.fit = fit;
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
}

impl ComicPageDecoder for BiliPageDecoder {
    fn decode_gray(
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

        let canvas = if let Some(path) = path_opt
            && let Ok(bytes) = fs::read(path)
            && let Ok((src, sw, sh)) =
                decode_bytes_to_gray8_with_cancel(&bytes, || cancelled.load(Ordering::Acquire))
        {
            if cancelled.load(Ordering::Acquire) {
                return Err("cancelled".into());
            }
            fit_luma_into_canvas(&src, sw, sh, snap.canvas_w, snap.canvas_h, snap.fit)
                .map_err(|e| e.to_string())?
        } else {
            synthetic_manga_gray8(snap.canvas_w, snap.canvas_h, page_index)
        };

        Ok(DecodedGrayPage {
            width: snap.canvas_w,
            height: snap.canvas_h,
            pixels: canvas,
        })
    }
}

/// Bounded cover thumbnail store (`CoverThumbStore`) + prioritized background
/// manga prefetch pipeline (`ComicPrefetchPipeline`).
pub struct MangaImagePipeline {
    thumbs: Mutex<CoverThumbStore>,
    thumb_size: (u32, u32),
    decoder: Arc<BiliPageDecoder>,
    prefetch: ComicPrefetchPipeline,
    geom: SurfaceGeometry,
    fit: FitMode,
    dither: SpatialDither,
    dark_mode: bool,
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
        let thumb_cfg = if is_scribe {
            CoverThumbConfig::for_scribe()
        } else {
            CoverThumbConfig::for_kpw6()
        };
        let thumb_size = if is_scribe { (360, 480) } else { (280, 360) };
        let (cw, ch) = upright_canvas_size(geom.fb_width, geom.fb_height, geom.rotation);
        let decoder = Arc::new(BiliPageDecoder::new(cw, ch, fit));
        let cfg = Self::build_prefetch_config(geom, dither, dark_mode, is_scribe);
        let prefetch = ComicPrefetchPipeline::new(Arc::clone(&decoder), cfg);
        Self {
            thumbs: Mutex::new(CoverThumbStore::new(cover_thumb_dir, thumb_cfg)),
            thumb_size,
            decoder,
            prefetch,
            geom,
            fit,
            dither,
            dark_mode,
            is_scribe,
            active_episode_id: String::new(),
            active_total_pages: 0,
        }
    }

    fn build_prefetch_config(
        geom: SurfaceGeometry,
        dither: SpatialDither,
        dark_mode: bool,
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
            crop_borders: false,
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
        let (cw, ch) = upright_canvas_size(
            self.geom.fb_width,
            self.geom.fb_height,
            self.geom.rotation,
        );
        self.active_episode_id = episode_id.to_owned();
        self.active_total_pages = total_pages;
        self.decoder
            .update_episode(episode_id, page_paths, cw, ch, self.fit);
        self.prefetch.clear();
        self.prefetch.set_current_page(initial_page, total_pages);
    }

    /// Register a newly downloaded online page file into the active episode and
    /// re-trigger prefetch if it is near the reader's current page.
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
        // Clear stale synthetic placeholder if this page was cached before download finished.
        self.prefetch.clear();
        self.prefetch.set_current_page(current_page, total_pages);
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
        if self.geom == geom
            && self.fit == fit
            && self.dither == dither
            && self.dark_mode == dark_mode
        {
            return;
        }
        self.geom = geom;
        self.fit = fit;
        self.dither = dither;
        self.dark_mode = dark_mode;
        let (cw, ch) = upright_canvas_size(geom.fb_width, geom.fb_height, geom.rotation);
        if let Ok(mut snap) = self.decoder.snapshot.write() {
            snap.canvas_w = cw;
            snap.canvas_h = ch;
            snap.fit = fit;
        }
        let cfg = Self::build_prefetch_config(geom, dither, dark_mode, self.is_scribe);
        self.prefetch.reconfigure(cfg);
        if let Some((cur, total)) = current_page {
            self.prefetch.set_current_page(cur, total);
        }
    }

    /// Update the active prefetch window (`current > +1 > +2 > -1`) on every page turn.
    pub fn notify_current_page(&self, page_index: usize, total_pages: usize) {
        self.prefetch.set_current_page(page_index, total_pages);
    }

    /// Non-blocking cache probe indicating whether `page_index` is already warm.
    pub fn is_page_warm(&self, page_index: usize) -> bool {
        self.prefetch.get_cached(page_index).is_some()
    }

    /// Retrieve the prepared page (instant RAM hit if prefetched; otherwise waits
    /// on the prioritized background worker) and schedules `current > +1 > +2 > -1`.
    /// Returns `(preencoded_image, prepared_page, was_warm_hit)`.
    pub fn acquire_page(
        &mut self,
        page_index: usize,
        total_pages: usize,
    ) -> (GrayImageRef, Option<Arc<PreparedComicPage>>, bool) {
        if let Some(hit) = self.prefetch.get_cached(page_index) {
            self.prefetch.set_current_page(page_index, total_pages);
            let img = hit.image.clone();
            return (img, Some(hit), true);
        }
        self.prefetch.set_current_page(page_index, total_pages);
        if let Some(ready) = self
            .prefetch
            .wait_for_page(page_index, Duration::from_secs(3))
        {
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

    /// Render a vertical slice of a webtoon strip for `ReadingMode::VerticalStrip`.
    pub fn render_vertical_slice(
        &self,
        prepared: &PreparedComicPage,
        strip: &VerticalStripState,
    ) -> Option<GrayImageRef> {
        let gray = prepared.canonical_gray.as_deref()?;
        let (cw, ch) = upright_canvas_size(
            self.geom.fb_width,
            self.geom.fb_height,
            self.geom.rotation,
        );
        let (off_y, vis_h) = strip.visible_window();
        let src_h = prepared.display_height.max(1);
        let crop_y = ((u64::from(off_y) * u64::from(src_h))
            / u64::from(strip.total_scaled_height.max(1))) as u32;
        let crop_h = (((u64::from(vis_h) * u64::from(src_h))
            / u64::from(strip.total_scaled_height.max(1))) as u32)
            .clamp(1, src_h.saturating_sub(crop_y).max(1));
        let crop = SourceRect {
            x: 0,
            y: crop_y.min(src_h.saturating_sub(1)),
            width: prepared.display_width,
            height: crop_h,
        };
        let mut resized = resize_gray_triangle_q15(
            gray,
            prepared.display_width,
            prepared.display_height,
            crop,
            cw,
            ch,
        )
        .ok()?;
        let _ = apply_spatial_dither(
            &mut resized,
            cw as usize,
            ch as usize,
            self.dither.to_imaging(),
        );
        Some(encode_preencoded_canvas_with_dark_mode(
            &resized,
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

    /// Composite a `SpreadPair` (side-by-side portrait pages or solo wide spread)
    /// into a single pre-encoded physical scanout buffer for `ReadingMode::DoubleSpread`.
    pub fn render_double_spread(
        &mut self,
        spread: SpreadPair,
        total_pages: usize,
    ) -> GrayImageRef {
        match spread {
            SpreadPair::Single(page_idx) => self.acquire_page(page_idx, total_pages).0,
            SpreadPair::Pair { left, right, .. } => {
                let (_, left_p, _) = self.acquire_page(left, total_pages);
                let (_, right_p, _) = self.acquire_page(right, total_pages);
                let (cw, ch) = upright_canvas_size(
                    self.geom.fb_width,
                    self.geom.fb_height,
                    self.geom.rotation,
                );
                let half_w = (cw / 2).max(1);
                let mut canvas = vec![0xFFu8; (cw as usize) * (ch as usize)];
                for (slot_idx, opt) in [left_p, right_p].into_iter().enumerate() {
                    if let Some(p) = opt
                        && let Some(gray) = p.canonical_gray.as_deref()
                    {
                        let (dw, dh) =
                            fit_dimensions(p.display_width, p.display_height, half_w, ch, FitMode::Page);
                        let dx = slot_idx * (half_w as usize)
                            + ((half_w.saturating_sub(dw)) / 2) as usize;
                        let dy = ((ch.saturating_sub(dh)) / 2) as usize;
                        let _ = resize_gray_triangle_q15_fused_into_canvas::<()>(
                            gray,
                            p.display_width,
                            p.display_height,
                            SourceRect::full(p.display_width, p.display_height),
                            dw,
                            dh,
                            &mut canvas,
                            cw as usize,
                            dx,
                            dy,
                            None,
                            || Ok(()),
                            &|_row_idx, src_row, dst_row| {
                                dst_row.copy_from_slice(src_row);
                                0
                            },
                        );
                    }
                }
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

    pub fn clear_pages(&mut self) {
        self.prefetch.clear();
    }

    pub fn clear_all(&mut self) {
        self.prefetch.clear();
        if let Ok(mut thumbs) = self.thumbs.lock() {
            thumbs.clear_ram();
        }
    }

    pub fn cached_page_count(&self) -> usize {
        self.prefetch.cached_page_count()
    }
}
