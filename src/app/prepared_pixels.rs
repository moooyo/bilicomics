//! Immutable worker-prepared opaque RGB pixels for constant-size UI attachment.
//!
//! Storing opaque `Rgb8Pixel` instead of `Rgba8Pixel` cuts Reader memory
//! bandwidth by 25% and routes full-screen comic draws through Slint's
//! non-blending `TexturePixelFormat::Rgb` fast path without per-pixel alpha
//! division. Conversion happens on the worker before delivery, never during UI
//! import.

use anyhow::{Result, ensure};
use slint::{Image, Rgb8Pixel, SharedPixelBuffer};

#[derive(Clone, Debug)]
pub(super) struct PreparedPixels {
    pixels: SharedPixelBuffer<Rgb8Pixel>,
}

impl PreparedPixels {
    /// Expand finalized 8-bit grayscale bytes directly into an opaque Slint
    /// `SharedPixelBuffer<Rgb8Pixel>` without allocating an intermediate RGBA8
    /// canvas. Cancellation is checked before and after expansion, and cancelled
    /// payloads are discarded.
    pub(super) fn from_luma_owned(
        luma: Vec<u8>, width: u32, height: u32, mut cancelled: impl FnMut() -> bool,
    ) -> Result<Option<Self>> {
        if cancelled() { return Ok(None); }
        let count = u64::from(width).checked_mul(u64::from(height));
        ensure!(width > 0 && height > 0 && count.is_some_and(|count|
            count <= crate::reader::MAX_VIEWPORT_PIXELS), "Invalid prepared pixel dimensions");
        let length = usize::try_from(count.unwrap())?;
        ensure!(luma.len() == length, "Prepared grayscale length does not match its dimensions");
        let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(width, height);
        expand_luma_to_rgb8(&luma, pixels.make_mut_bytes());
        if cancelled() { return Ok(None); }
        // Retain only the Slint allocation; drop the 1-byte luma buffer immediately.
        drop(luma);
        Ok(Some(Self { pixels }))
    }

    pub(super) fn width(&self) -> u32 { self.pixels.width() }
    pub(super) fn height(&self) -> u32 { self.pixels.height() }
    pub(super) fn byte_len(&self) -> usize { self.pixels.as_bytes().len() }
    pub(super) fn as_bytes(&self) -> &[u8] { self.pixels.as_bytes() }

    /// Call on the UI thread after all generation and geometry checks pass.
    pub(super) fn into_image(self) -> Image { Image::from_rgb8(self.pixels) }

    /// Attach another UI reference without making the payload mutable or copied.
    pub(super) fn image(&self) -> Image { Image::from_rgb8(self.pixels.clone()) }

    #[cfg(test)]
    pub(super) fn same_allocation(&self, other: &Self) -> bool {
        self.allocation_key() == other.allocation_key()
    }

    fn allocation_key(&self) -> (usize, usize) {
        (self.pixels.as_bytes().as_ptr() as usize, self.byte_len())
    }
}

/// Expand 1-byte grayscale values into packed 3-byte RGB triples, writing
/// 4 pixels (12 bytes = 3 words) per step to reduce byte-store pressure on ARM.
fn expand_luma_to_rgb8(luma: &[u8], rgb: &mut [u8]) {
    let mut src_chunks = luma.chunks_exact(4);
    let mut dst_chunks = rgb.chunks_exact_mut(12);
    for (src, dst) in (&mut src_chunks).zip(&mut dst_chunks) {
        let [a, b, c, d] = [src[0], src[1], src[2], src[3]];
        dst.copy_from_slice(&[a, a, a, b, b, b, c, c, c, d, d, d]);
    }
    for (&tone, dst) in src_chunks.remainder().iter().zip(dst_chunks.into_remainder().chunks_exact_mut(3)) {
        dst[0] = tone;
        dst[1] = tone;
        dst[2] = tone;
    }
}

/// A frame has at most three raster slots. Compare live allocation identities,
/// without pixel comparisons or an additional allocation on the UI thread.
pub(super) fn unique_pixel_bytes(pixels: &[&PreparedPixels]) -> u64 {
    pixels.iter().enumerate().fold(0u64, |total, (index, payload)| {
        let identity = payload.allocation_key();
        if pixels[..index].iter().any(|previous| previous.allocation_key() == identity) { total }
        else { total.saturating_add(payload.byte_len() as u64) }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepared(luma: Vec<u8>, width: u32, height: u32) -> PreparedPixels {
        PreparedPixels::from_luma_owned(luma, width, height, || false).unwrap().unwrap()
    }

    #[test]
    fn shared_pixels_are_send_sync_and_preserve_every_luma_component() {
        fn require_send_sync<T: Send + Sync>() {}
        require_send_sync::<PreparedPixels>();
        let pixels = prepared(vec![0, 204], 2, 1);
        assert_eq!(pixels.as_bytes(), [0, 0, 0, 204, 204, 204]);
        assert_eq!((pixels.width(), pixels.height(), pixels.byte_len()), (2, 1, 6));
        for len in 1..=7 {
            let input: Vec<u8> = (0..len as u8).map(|i| i.wrapping_mul(37)).collect();
            let expanded = prepared(input.clone(), len as u32, 1);
            let expected: Vec<u8> = input.iter().flat_map(|&g| [g, g, g]).collect();
            assert_eq!(expanded.as_bytes(), expected.as_slice());
        }
    }

    #[test]
    fn ui_images_and_shared_clones_keep_the_worker_allocation() {
        let pixels = prepared(vec![17, 255], 2, 1);
        let address = pixels.as_bytes().as_ptr();
        let clone = pixels.clone();
        assert!(pixels.same_allocation(&clone));
        assert_eq!(pixels.image().to_rgb8().unwrap().as_bytes().as_ptr(), address);
        assert_eq!(clone.into_image().to_rgb8().unwrap().as_bytes().as_ptr(), address);
        assert_eq!(pixels.as_bytes(), [17, 17, 17, 255, 255, 255]);
    }

    #[test]
    fn malformed_payloads_and_pre_cancelled_work_are_never_published() {
        assert!(PreparedPixels::from_luma_owned(vec![0; 1], 2, 1, || false).is_err());
        assert!(PreparedPixels::from_luma_owned(Vec::new(), 0, 1, || false).is_err());
        assert!(PreparedPixels::from_luma_owned(vec![0; 2], 2, 1, || true).unwrap().is_none());
    }

    #[test]
    fn payload_accounting_counts_live_clones_once_and_equal_distinct_buffers_twice() {
        let first = prepared(vec![17], 1, 1);
        let clone = first.clone();
        let other = prepared(vec![17], 1, 1);
        assert_eq!(unique_pixel_bytes(&[&first, &clone]), 3);
        assert_eq!(unique_pixel_bytes(&[&first, &clone, &other]), 6);
        assert_eq!(unique_pixel_bytes(&[]), 0);
        assert_eq!(first.as_bytes(), other.as_bytes());
        assert!(!first.same_allocation(&other));
    }

    #[test]
    fn a_wide_single_row_is_discarded_when_cancelled_after_the_bounded_copy() {
        let width = 65_537;
        let mut checks = 0;
        let outcome = PreparedPixels::from_luma_owned(vec![255; width], width as u32, 1, || {
            checks += 1;
            checks >= 2
        }).unwrap();
        assert!(outcome.is_none());
        assert_eq!(checks, 2);
    }
}
