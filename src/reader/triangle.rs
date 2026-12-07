//! Thin reader adapter over `kindle_imaging::triangle_q15`.
//!
//! Preserves `GrayImage` color-space metadata, clamped `SourceRect` semantics,
//! cooperative `RenderCancellation` checkpoints, `PIXEL_BUFFER_POOL` allocation
//! for optional `keep_resized`, and row-fused luma canvas painting.

use image::{GenericImageView, GrayImage};
use kindle_imaging::triangle_q15::{
    SourceRect as ImagingSourceRect,
    resize_gray_triangle_q15_fused_into_canvas,
    resize_gray_triangle_q15_into_with_cancel,
};

use super::{RenderCancellation, RenderWork, SourceRect};

#[cfg(test)]
mod tests;

fn clamp_crop(source: &GrayImage, crop: SourceRect) -> ImagingSourceRect {
    let (source_width, source_height) = source.dimensions();
    let x = crop.x.min(source_width);
    let y = crop.y.min(source_height);
    let width = crop.width.min(source_width - x);
    let height = crop.height.min(source_height - y);
    ImagingSourceRect { x, y, width, height }
}

/// Resize the same immutable crop used by the generic reader path.
pub(super) fn resize(source: &GrayImage, crop: SourceRect, width: u32, height: u32) -> GrayImage {
    let clamped = clamp_crop(source, crop);
    let mut output = source.buffer_with_dimensions(width, height);
    if clamped.width == 0 || clamped.height == 0 || width == 0 || height == 0 {
        return output;
    }
    resize_gray_triangle_q15_into_with_cancel(
        source.as_raw(),
        source.width(),
        source.height(),
        clamped,
        width,
        height,
        output.as_mut(),
        || Ok::<(), ()>(()),
    )
    .expect("clamped Q15 triangle resize cannot fail");
    output
}

#[cfg(test)]
pub(super) fn resize_reference(source: &GrayImage, crop: SourceRect, width: u32, height: u32) -> GrayImage {
    resize(source, crop, width, height)
}

/// Outcome of attempting row-fused resize + luma canvas quantization.
pub(super) enum FusedResizeLuma {
    Ready { resized: Option<GrayImage>, dark_pixels: u64 },
    Fallback,
    Cancelled,
}

/// Resize `crop` into `width x height` and quantize each output row straight from
/// L1 cache into `canvas` at `(left, top)`, optionally retaining the unquantized
/// `GrayImage` for the CPU resize cache.
#[allow(clippy::too_many_arguments)]
pub(super) fn resize_and_paint_luma_cancellable<F>(
    source: &GrayImage,
    crop: SourceRect,
    width: u32,
    height: u32,
    canvas: &mut [u8],
    canvas_stride: usize,
    left: usize,
    top: usize,
    keep_resized: bool,
    cancellation: &RenderCancellation<'_>,
    paint_row: F,
) -> FusedResizeLuma
where
    F: Fn(usize, &[u8], &mut [u8]) -> u64 + Sync,
{
    let enabled = cancellation.is_enabled();
    if enabled && cancellation.is_cancelled(RenderWork::Boundary, 0) {
        return FusedResizeLuma::Cancelled;
    }
    let clamped = clamp_crop(source, crop);
    if clamped.width == 0 || clamped.height == 0 || width == 0 || height == 0
        || (clamped.width, clamped.height) == (width, height)
    {
        return FusedResizeLuma::Fallback;
    }

    let Some(dst_len) = (width as usize).checked_mul(height as usize) else {
        return FusedResizeLuma::Fallback;
    };
    let mut resized = if keep_resized {
        let pixels = super::resources::take_pixel_buffer(dst_len);
        GrayImage::from_raw(width, height, pixels)
    } else {
        None
    };

    let mut checks = 0usize;
    let result = resize_gray_triangle_q15_fused_into_canvas(
        source.as_raw(),
        source.width(),
        source.height(),
        clamped,
        width,
        height,
        canvas,
        canvas_stride,
        left,
        top,
        resized.as_mut().map(|img| -> &mut [u8] { img.as_mut() }),
        || -> Result<(), ()> {
            if !enabled {
                return Ok(());
            }
            let completed = checks;
            checks += 1;
            if cancellation.is_cancelled(RenderWork::ResizeHorizontal, completed) {
                Err(())
            } else {
                Ok(())
            }
        },
        &paint_row,
    );

    match result {
        Ok(dark_pixels) => {
            if enabled && cancellation.is_cancelled(RenderWork::Boundary, 0) {
                FusedResizeLuma::Cancelled
            } else {
                FusedResizeLuma::Ready { resized, dark_pixels }
            }
        }
        Err(Err(())) => FusedResizeLuma::Cancelled,
        Err(Ok(_)) => FusedResizeLuma::Fallback,
    }
}

/// Application workers may abandon obsolete work between bounded CPU blocks.
/// A disabled cancellation source uses the default path without atomic loads.
pub(super) fn resize_cancellable(
    source: &GrayImage,
    crop: SourceRect,
    width: u32,
    height: u32,
    cancellation: &RenderCancellation<'_>,
) -> Option<GrayImage> {
    if !cancellation.is_enabled() {
        return Some(resize(source, crop, width, height));
    }
    if cancellation.is_cancelled(RenderWork::Boundary, 0) {
        return None;
    }
    let clamped = clamp_crop(source, crop);
    let mut output = source.buffer_with_dimensions(width, height);
    if clamped.width == 0 || clamped.height == 0 || width == 0 || height == 0 {
        return (!cancellation.is_cancelled(RenderWork::Boundary, 0)).then_some(output);
    }
    let work = if (clamped.width, clamped.height) == (width, height) {
        RenderWork::ResizeCopy
    } else {
        RenderWork::ResizeHorizontal
    };
    let mut checks = 0usize;
    let result = resize_gray_triangle_q15_into_with_cancel(
        source.as_raw(),
        source.width(),
        source.height(),
        clamped,
        width,
        height,
        output.as_mut(),
        || -> Result<(), ()> {
            let completed = checks;
            checks += 1;
            if cancellation.is_cancelled(work, completed) {
                Err(())
            } else {
                Ok(())
            }
        },
    );
    match result {
        Ok(()) => (!cancellation.is_cancelled(RenderWork::Boundary, 0)).then_some(output),
        Err(Err(())) => None,
        Err(Ok(err)) => unreachable!("clamped Q15 triangle resize failed unexpectedly: {err}"),
    }
}
