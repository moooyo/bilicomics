//! Immutable worker-prepared reader pixel storage for constant-size UI and
//! direct Kindle framebuffer attachment.
//!
//! On Kindle production runs with content-only direct Gray8 presentation,
//! primary reader frames stay as their finalized 1-byte `Arc<Vec<u8>>` luma
//! buffer (zero RGB8 expansion on the worker and zero Slint compositing on the
//! UI thread), lazily materializing an opaque `SharedPixelBuffer<Rgb8Pixel>`
//! only if an overlay or menu needs Slint to composite over the page.
//! Desktop, demo, spread, and thumbnail frames materialize opaque `Rgb8Pixel`
//! on the worker before delivery.

#[cfg(all(feature = "kindle", target_os = "linux"))]
mod imp {
    use std::sync::Arc;

    use anyhow::Result;
    use slint::Image;
    use slint_backend_kindle::prepared_pixels::{
        PreparedPixels as KitPreparedPixels, unique_pixel_bytes as kit_unique_pixel_bytes,
    };

    #[derive(Clone, Debug)]
    pub struct PreparedPixels(KitPreparedPixels);

    impl PreparedPixels {
        /// Expand finalized 8-bit grayscale bytes directly into an opaque Slint
        /// `SharedPixelBuffer<Rgb8Pixel>` on the worker thread.
        pub fn from_luma_owned(
            luma: Vec<u8>, width: u32, height: u32, cancelled: impl FnMut() -> bool,
        ) -> Result<Option<Self>> {
            Ok(KitPreparedPixels::from_luma_owned(
                luma,
                width,
                height,
                crate::reader::MAX_VIEWPORT_PIXELS,
                Some(crate::reader::resources::pixel_buffer_pool()),
                cancelled,
            )?.map(Self))
        }

        /// Retain finalized 8-bit grayscale bytes without expanding to RGB8 until
        /// needed by Slint (e.g. when a menu or overlay opens over the page).
        pub fn from_luma_deferred(
            luma: Vec<u8>, width: u32, height: u32, cancelled: impl FnMut() -> bool,
        ) -> Result<Option<Self>> {
            Ok(KitPreparedPixels::from_luma_deferred(
                luma,
                width,
                height,
                crate::reader::MAX_VIEWPORT_PIXELS,
                Some(crate::reader::resources::pixel_buffer_pool_arc()),
                cancelled,
            )?.map(Self))
        }

        pub fn width(&self) -> u32 { self.0.width() }
        pub fn height(&self) -> u32 { self.0.height() }
        pub fn is_deferred_luma(&self) -> bool { self.0.is_deferred_luma() }
        pub fn luma_arc(&self) -> Option<Arc<Vec<u8>>> { self.0.luma_arc() }
        #[cfg(test)]
        pub fn byte_len(&self) -> usize { self.0.byte_len() }
        #[cfg(test)]
        pub fn as_bytes(&self) -> &[u8] { self.0.as_rgb_bytes() }
        pub fn into_image(self) -> Image { self.0.into_image() }
        pub fn image(&self) -> Image { self.0.image() }
        #[cfg(test)]
        pub fn same_allocation(&self, other: &Self) -> bool { self.0.same_allocation(&other.0) }
    }

    /// A frame has at most three raster slots. Compare live allocation identities,
    /// without pixel comparisons or an additional allocation on the UI thread.
    pub fn unique_pixel_bytes(pixels: &[&PreparedPixels]) -> u64 {
        let Some(first) = pixels.first() else { return 0; };
        if pixels.len() <= 4 {
            let mut stack = [&first.0; 4];
            for (dst, src) in stack.iter_mut().zip(pixels.iter()) {
                *dst = &src.0;
            }
            kit_unique_pixel_bytes(&stack[..pixels.len()])
        } else {
            let refs: Vec<&KitPreparedPixels> = pixels.iter().map(|payload| &payload.0).collect();
            kit_unique_pixel_bytes(&refs)
        }
    }
}

#[cfg(not(all(feature = "kindle", target_os = "linux")))]
mod imp {
    use std::sync::{Arc, OnceLock};

    use anyhow::{Result, ensure};
    use slint::{Image, Rgb8Pixel, SharedPixelBuffer};

    #[derive(Clone, Debug)]
    struct RecycledLuma(Option<Arc<Vec<u8>>>);

    impl RecycledLuma {
        fn new(luma: Vec<u8>) -> Self { Self(Some(Arc::new(luma))) }

        fn as_slice(&self) -> &[u8] {
            self.0.as_ref().expect("RecycledLuma is populated until Drop").as_slice()
        }

        fn arc_clone(&self) -> Arc<Vec<u8>> {
            self.0.as_ref().expect("RecycledLuma is populated until Drop").clone()
        }
    }

    impl Drop for RecycledLuma {
        fn drop(&mut self) {
            if let Some(arc) = self.0.take()
                && let Ok(buffer) = Arc::try_unwrap(arc)
            {
                crate::reader::resources::recycle_pixel_buffer(buffer);
            }
        }
    }

    #[derive(Clone, Debug)]
    enum Storage {
        Rgb(SharedPixelBuffer<Rgb8Pixel>),
        DeferredLuma {
            width: u32,
            height: u32,
            luma: RecycledLuma,
            rgb: Arc<OnceLock<SharedPixelBuffer<Rgb8Pixel>>>,
        },
    }

    #[derive(Clone, Debug)]
    pub struct PreparedPixels {
        storage: Storage,
    }

    impl PreparedPixels {
        pub fn from_luma_owned(
            luma: Vec<u8>, width: u32, height: u32, mut cancelled: impl FnMut() -> bool,
        ) -> Result<Option<Self>> {
            if cancelled() { return Ok(None); }
            validate_luma(&luma, width, height)?;
            let pixels = build_rgb8_buffer(&luma, width, height);
            crate::reader::resources::recycle_pixel_buffer(luma);
            if cancelled() { return Ok(None); }
            Ok(Some(Self { storage: Storage::Rgb(pixels) }))
        }

        pub fn from_luma_deferred(
            luma: Vec<u8>, width: u32, height: u32, mut cancelled: impl FnMut() -> bool,
        ) -> Result<Option<Self>> {
            if cancelled() { return Ok(None); }
            validate_luma(&luma, width, height)?;
            Ok(Some(Self {
                storage: Storage::DeferredLuma {
                    width,
                    height,
                    luma: RecycledLuma::new(luma),
                    rgb: Arc::new(OnceLock::new()),
                },
            }))
        }

        pub fn width(&self) -> u32 {
            match &self.storage {
                Storage::Rgb(pixels) => pixels.width(),
                Storage::DeferredLuma { width, .. } => *width,
            }
        }

        pub fn height(&self) -> u32 {
            match &self.storage {
                Storage::Rgb(pixels) => pixels.height(),
                Storage::DeferredLuma { height, .. } => *height,
            }
        }

        pub fn is_deferred_luma(&self) -> bool {
            matches!(self.storage, Storage::DeferredLuma { .. })
        }

        pub fn luma_arc(&self) -> Option<Arc<Vec<u8>>> {
            match &self.storage {
                Storage::DeferredLuma { luma, .. } => Some(luma.arc_clone()),
                Storage::Rgb(_) => None,
            }
        }

        pub fn byte_len(&self) -> usize {
            match &self.storage {
                Storage::Rgb(pixels) => pixels.as_bytes().len(),
                Storage::DeferredLuma { luma, rgb, .. } => {
                    luma.as_slice().len().saturating_add(rgb.get().map_or(0, |buf| buf.as_bytes().len()))
                }
            }
        }

        #[cfg(test)]
        pub fn as_bytes(&self) -> &[u8] { self.rgb_buffer().as_bytes() }

        pub fn into_image(self) -> Image {
            match self.storage {
                Storage::Rgb(pixels) => Image::from_rgb8(pixels),
                Storage::DeferredLuma { width, height, luma, rgb } => {
                    let buf = rgb.get_or_init(|| build_rgb8_buffer(luma.as_slice(), width, height)).clone();
                    Image::from_rgb8(buf)
                }
            }
        }

        pub fn image(&self) -> Image { Image::from_rgb8(self.rgb_buffer().clone()) }

        fn rgb_buffer(&self) -> &SharedPixelBuffer<Rgb8Pixel> {
            match &self.storage {
                Storage::Rgb(pixels) => pixels,
                Storage::DeferredLuma { width, height, luma, rgb } => {
                    rgb.get_or_init(|| build_rgb8_buffer(luma.as_slice(), *width, *height))
                }
            }
        }

        #[cfg(test)]
        pub fn same_allocation(&self, other: &Self) -> bool {
            self.allocation_key() == other.allocation_key()
        }

        fn allocation_key(&self) -> (usize, usize) {
            match &self.storage {
                Storage::Rgb(pixels) => (pixels.as_bytes().as_ptr() as usize, pixels.as_bytes().len()),
                Storage::DeferredLuma { luma, .. } => (luma.as_slice().as_ptr() as usize, self.byte_len()),
            }
        }
    }

    fn validate_luma(luma: &[u8], width: u32, height: u32) -> Result<()> {
        let count = u64::from(width).checked_mul(u64::from(height));
        ensure!(width > 0 && height > 0 && count.is_some_and(|count|
            count <= crate::reader::MAX_VIEWPORT_PIXELS), "Invalid prepared pixel dimensions");
        let length = usize::try_from(count.unwrap())?;
        ensure!(luma.len() == length, "Prepared grayscale length does not match its dimensions");
        Ok(())
    }

    fn build_rgb8_buffer(luma: &[u8], width: u32, height: u32) -> SharedPixelBuffer<Rgb8Pixel> {
        let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(width, height);
        kindle_imaging::gray8_to_rgb8_into(pixels.make_mut_bytes(), luma);
        pixels
    }

    pub fn unique_pixel_bytes(pixels: &[&PreparedPixels]) -> u64 {
        pixels.iter().enumerate().fold(0u64, |total, (index, payload)| {
            let identity = payload.allocation_key();
            if pixels[..index].iter().any(|previous| previous.allocation_key() == identity) { total }
            else { total.saturating_add(payload.byte_len() as u64) }
        })
    }
}

pub(super) use imp::{PreparedPixels, unique_pixel_bytes};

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
    fn deferred_luma_avoids_rgb_allocation_until_image_is_requested() {
        let pixels = PreparedPixels::from_luma_deferred(vec![17, 255, 136], 3, 1, || false).unwrap().unwrap();
        assert!(pixels.is_deferred_luma());
        assert_eq!(pixels.byte_len(), 3);
        let luma = pixels.luma_arc().unwrap();
        assert_eq!(luma.as_slice(), &[17, 255, 136]);
        let img = pixels.image();
        let rgb = img.to_rgb8().unwrap();
        assert_eq!(rgb.as_bytes(), &[17, 17, 17, 255, 255, 255, 136, 136, 136]);
        assert_eq!(pixels.byte_len(), 3 + 9);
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
        assert!(PreparedPixels::from_luma_deferred(vec![0; 1], 2, 1, || false).is_err());
        assert!(PreparedPixels::from_luma_deferred(vec![0; 2], 2, 1, || true).unwrap().is_none());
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
