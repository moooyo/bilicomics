//! Single-channel Q15 fixed-point specialization of separable Triangle resize.
//!
//! Sampling coordinates and normalized Triangle weights match image 0.25.10's
//! separable filter (see `vendor/image-triangle-reference-0.25.10/`), quantized
//! to exact-sum Q15 (`32768`) integer weights with a Q7 (`u16`) vertical
//! intermediate. Uniform colors map identically (`0..=255`), every pixel stays
//! within 1 LSB of the f32 reference, and all planned, fallback, single-thread,
//! multi-thread, and cancellable paths produce bit-for-bit identical output.

use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};

use image::{GenericImageView, GrayImage, imageops::FilterType};

use super::{RENDER_COPY_BLOCK_BYTES, RENDER_PIXEL_BLOCK, RenderCancellation, RenderWork, SourceRect};

const WEIGHT_BLOCK: usize = 64;
const Q15_SCALE: u32 = 1 << 15;
const VERT_ROUND: u32 = 1 << 7;
const VERT_SHIFT: u32 = 8;
const HORIZ_ROUND: u32 = 1 << 21;
const HORIZ_SHIFT: u32 = 22;
// Engage 2-thread row striping only for full-screen-class frames so small crops
// and thumbnails pay zero thread-spawn overhead.
const PARALLEL_MIN_PIXELS: u64 = 512 * 1024;
const PARALLEL_MIN_HEIGHT: u32 = 128;

// Element capacities of the two retained plan vectors, not allocator overhead
// or the source, vertical row/fallback matrix and output pixel buffers.
const HORIZONTAL_PLAN_BYTES: usize = 256 * 1024;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod streaming_tests;

/// Resize the same immutable crop used by the generic reader path.
pub(super) fn resize(source: &GrayImage, crop: SourceRect, width: u32, height: u32) -> GrayImage {
    resize_with_plan_budget(source, crop, width, height, HORIZONTAL_PLAN_BYTES)
}

#[cfg(test)]
pub(super) fn resize_reference(source: &GrayImage, crop: SourceRect, width: u32, height: u32) -> GrayImage {
    resize_with_plan_budget(source, crop, width, height, 0)
}

fn resize_with_plan_budget(source: &GrayImage, crop: SourceRect, width: u32, height: u32,
    plan_budget: usize) -> GrayImage
{
    let view = image::imageops::crop_imm(source, crop.x, crop.y, crop.width, crop.height);
    let (source_width, source_height) = view.dimensions();
    if source_width == 0 || source_height == 0 || width == 0 || height == 0
        || (source_width, source_height) == (width, height)
    {
        return image::imageops::resize(&*view, width, height, FilterType::Triangle);
    }

    let source_stride = source.width() as usize;
    let intermediate_stride = source_width as usize;
    let source_pixels = source.as_raw();
    let crop_x = crop.x as usize;
    let crop_y = crop.y as usize;
    let vertical = Axis::new(source_height, height);
    let horizontal = Axis::new(source_width, width);
    let plan = match HorizontalPlan::build(&horizontal, width, plan_budget, None) {
        PlanBuild::Ready(plan) => Some(plan),
        PlanBuild::Fallback => None,
        PlanBuild::Cancelled => unreachable!("The default resize has no cancellation source"),
    };
    let output_stride = width as usize;
    if let Some(plan) = plan {
        if let Some(mut row) = try_row_buffer(intermediate_stride) {
            let fast = plan.build_fast(intermediate_stride);
            let mut output = view.buffer_with_dimensions(width, height);
            let output_pixels: &mut [u8] = output.as_mut();
            let mut weights = Vec::new();
            let mut scratch = Vec::new();
            for output_y in 0..height {
                let first = vertical.weights(output_y, &mut weights, &mut scratch) as usize;
                let source_start = (crop_y + first) * source_stride + crop_x;
                write_vertical_row(source_pixels, source_stride, source_start, &weights, &mut row);
                let output_row = output_y as usize * output_stride;
                let out_slice = &mut output_pixels[output_row..output_row + output_stride];
                write_horizontal_planned(&row, &plan, fast.as_ref(), out_slice);
            }
            return output;
        }
    }

    let mut intermediate = full_intermediate(intermediate_stride, height);
    let mut weights = Vec::new();
    let mut scratch = Vec::new();
    for output_y in 0..height {
        let first = vertical.weights(output_y, &mut weights, &mut scratch) as usize;
        let source_start = (crop_y + first) * source_stride + crop_x;
        let output_row = output_y as usize * intermediate_stride;
        write_vertical_row(source_pixels, source_stride, source_start, &weights,
            &mut intermediate[output_row..output_row + intermediate_stride]);
    }
    drop(weights);
    let mut output = view.buffer_with_dimensions(width, height);
    let output_pixels: &mut [u8] = output.as_mut();
    let mut weights = Vec::new();
    for output_x in 0..width {
        let first = horizontal.weights(output_x, &mut weights, &mut scratch) as usize;
        for y in 0..height as usize {
            let input_row = y * intermediate_stride;
            let total = accumulate_q15_row(&intermediate[input_row + first..input_row + first + weights.len()], &weights);
            output_pixels[y * output_stride + output_x as usize] = finish_horizontal_u8(total);
        }
    }
    output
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
    if cancellation.is_cancelled(RenderWork::Boundary, 0) {
        return FusedResizeLuma::Cancelled;
    }
    let view = image::imageops::crop_imm(source, crop.x, crop.y, crop.width, crop.height);
    let (source_width, source_height) = view.dimensions();
    if source_width == 0 || source_height == 0 || width == 0 || height == 0
        || (source_width, source_height) == (width, height)
    {
        return FusedResizeLuma::Fallback;
    }
    let source_stride = source.width() as usize;
    let intermediate_stride = source_width as usize;
    let source_pixels = source.as_raw();
    let crop_x = crop.x as usize;
    let crop_y = crop.y as usize;
    let vertical = Axis::new(source_height, height);
    let horizontal = Axis::new(source_width, width);
    let plan = match HorizontalPlan::build(&horizontal, width, HORIZONTAL_PLAN_BYTES, Some(cancellation)) {
        PlanBuild::Ready(plan) => plan,
        PlanBuild::Fallback => return FusedResizeLuma::Fallback,
        PlanBuild::Cancelled => return FusedResizeLuma::Cancelled,
    };
    if cancellation.is_cancelled(RenderWork::Boundary, 0) {
        return FusedResizeLuma::Cancelled;
    }
    let Some(mut row_a) = try_row_buffer(intermediate_stride) else {
        return FusedResizeLuma::Fallback;
    };
    let fast = plan.build_fast(intermediate_stride);
    let output_stride = width as usize;
    let mut resized = if keep_resized {
        let pixels = super::resources::take_pixel_buffer(output_stride * height as usize);
        GrayImage::from_raw(width, height, pixels)
    } else {
        None
    };

    if height >= PARALLEL_MIN_HEIGHT
        && u64::from(width) * u64::from(height) >= PARALLEL_MIN_PIXELS
        && let Some(flag) = cancellation.parallel_flag()
        && let Some(mut row_b) = try_row_buffer(intermediate_stride)
    {
        let mid = height / 2;
        let canvas_split = (top + mid as usize) * canvas_stride;
        let (canvas_top_all, canvas_bot) = canvas.split_at_mut(canvas_split);
        let canvas_top = &mut canvas_top_all[top * canvas_stride..];
        let (res_top, res_bot) = match resized.as_mut() {
            Some(img) => {
                let raw: &mut [u8] = img.as_mut();
                let (t, b) = raw.split_at_mut(mid as usize * output_stride);
                (Some(t), Some(b))
            }
            None => (None, None),
        };
        let run_band = |start_y: u32, end_y: u32, row: &mut [u16], c_band: &mut [u8], mut r_band: Option<&mut [u8]>| -> Option<u64> {
            let mut weights = Vec::new();
            let mut scratch = Vec::new();
            let mut out_row = vec![0u8; output_stride];
            let mut dark = 0u64;
            for (local_y, output_y) in (start_y..end_y).enumerate() {
                if local_y & 7 == 0 && flag.load(Ordering::Acquire) {
                    return None;
                }
                let first = vertical.weights(output_y, &mut weights, &mut scratch) as usize;
                let source_start = (crop_y + first) * source_stride + crop_x;
                write_vertical_row(source_pixels, source_stride, source_start, &weights, row);
                write_horizontal_planned(row, &plan, fast.as_ref(), &mut out_row);
                let dst_start = local_y * canvas_stride + left;
                dark += paint_row(output_y as usize, &out_row, &mut c_band[dst_start..dst_start + output_stride]);
                if let Some(ref mut rb) = r_band {
                    let r_start = local_y * output_stride;
                    rb[r_start..r_start + output_stride].copy_from_slice(&out_row);
                }
            }
            Some(dark)
        };
        let (top_dark, bot_dark) = std::thread::scope(|scope| {
            let bot = scope.spawn(|| run_band(mid, height, &mut row_b, canvas_bot, res_bot));
            let top_res = run_band(0, mid, &mut row_a, canvas_top, res_top);
            let bot_res = bot.join().ok().flatten();
            (top_res, bot_res)
        });
        let (Some(td), Some(bd)) = (top_dark, bot_dark) else {
            return FusedResizeLuma::Cancelled;
        };
        if flag.load(Ordering::Acquire) {
            return FusedResizeLuma::Cancelled;
        }
        return FusedResizeLuma::Ready { resized, dark_pixels: td + bd };
    }

    let mut weights = Vec::new();
    let mut scratch = Vec::new();
    let mut out_row = vec![0u8; output_stride];
    let mut dark = 0u64;
    for output_y in 0..height {
        let Some(first) = vertical.weights_cancellable(output_y, &mut weights, &mut scratch, cancellation) else {
            return FusedResizeLuma::Cancelled;
        };
        let source_start = (crop_y + first as usize) * source_stride + crop_x;
        if write_vertical_row_cancellable(
            source_pixels, source_stride, source_start, &weights, &mut row_a,
            output_y as usize * intermediate_stride, cancellation,
        ).is_none() {
            return FusedResizeLuma::Cancelled;
        }
        let output_row = output_y as usize * output_stride;
        if let Some(fast) = fast.as_ref() {
            for first_x in (0..output_stride).step_by(RENDER_PIXEL_BLOCK) {
                if cancellation.is_cancelled(RenderWork::ResizeHorizontal, output_row + first_x) {
                    return FusedResizeLuma::Cancelled;
                }
                let end_x = (first_x + RENDER_PIXEL_BLOCK).min(output_stride);
                write_horizontal_fast_span(&row_a, fast, first_x, end_x, &mut out_row[first_x..end_x]);
            }
        } else {
            let coeffs = plan.coefficients.as_slice();
            for first_x in (0..output_stride).step_by(RENDER_PIXEL_BLOCK) {
                if cancellation.is_cancelled(RenderWork::ResizeHorizontal, output_row + first_x) {
                    return FusedResizeLuma::Cancelled;
                }
                let end_x = (first_x + RENDER_PIXEL_BLOCK).min(output_stride);
                for x in first_x..end_x {
                    let column = &plan.columns[x];
                    let len = column.length;
                    let total = if len > WEIGHT_BLOCK {
                        let Some(t) = accumulate_long_q15(
                            &row_a[column.first..column.first + len],
                            &coeffs[column.offset..column.offset + len],
                            cancellation, RenderWork::ResizeHorizontal, output_row + x,
                        ) else {
                            return FusedResizeLuma::Cancelled;
                        };
                        t
                    } else {
                        accumulate_q15_row(
                            &row_a[column.first..column.first + len],
                            &coeffs[column.offset..column.offset + len],
                        )
                    };
                    out_row[x] = finish_horizontal_u8(total);
                }
            }
        }
        let dst_start = (top + output_y as usize) * canvas_stride + left;
        dark += paint_row(output_y as usize, &out_row, &mut canvas[dst_start..dst_start + output_stride]);
        if let Some(ref mut img) = resized {
            let raw: &mut [u8] = img.as_mut();
            raw[output_row..output_row + output_stride].copy_from_slice(&out_row);
        }
    }
    if cancellation.is_cancelled(RenderWork::Boundary, 0) {
        return FusedResizeLuma::Cancelled;
    }
    FusedResizeLuma::Ready { resized, dark_pixels: dark }
}

/// Application workers may abandon obsolete work between bounded CPU blocks.
/// A disabled cancellation source uses the default path without atomic loads.
pub(super) fn resize_cancellable(source: &GrayImage, crop: SourceRect, width: u32, height: u32,
    cancellation: &RenderCancellation<'_>) -> Option<GrayImage>
{
    resize_cancellable_with_plan_budget(source, crop, width, height, cancellation, HORIZONTAL_PLAN_BYTES)
}

fn resize_cancellable_with_plan_budget(source: &GrayImage, crop: SourceRect, width: u32, height: u32,
    cancellation: &RenderCancellation<'_>, plan_budget: usize) -> Option<GrayImage>
{
    if !cancellation.is_enabled() { return Some(resize_with_plan_budget(source, crop, width, height, plan_budget)); }
    if cancellation.is_cancelled(RenderWork::Boundary, 0) { return None; }
    let view = image::imageops::crop_imm(source, crop.x, crop.y, crop.width, crop.height);
    let (source_width, source_height) = view.dimensions();
    if source_width == 0 || source_height == 0 || width == 0 || height == 0 {
        let output = image::imageops::resize(&*view, width, height, FilterType::Triangle);
        return (!cancellation.is_cancelled(RenderWork::Boundary, 0)).then_some(output);
    }
    if (source_width, source_height) == (width, height) {
        let mut output = view.buffer_with_dimensions(width, height);
        let output_pixels: &mut [u8] = output.as_mut();
        let pixels = source.as_raw();
        let source_stride = source.width() as usize;
        let width = width as usize;
        for y in 0..height as usize {
            let input_start = (crop.y as usize + y) * source_stride + crop.x as usize;
            let input = &pixels[input_start..input_start + width];
            let output = &mut output_pixels[y * width..(y + 1) * width];
            for first in (0..width).step_by(RENDER_COPY_BLOCK_BYTES) {
                if cancellation.is_cancelled(RenderWork::ResizeCopy, y * width + first) { return None; }
                let end = (first + RENDER_COPY_BLOCK_BYTES).min(width);
                output[first..end].copy_from_slice(&input[first..end]);
            }
        }
        return (!cancellation.is_cancelled(RenderWork::Boundary, 0)).then_some(output);
    }

    let source_stride = source.width() as usize;
    let intermediate_stride = source_width as usize;
    let source_pixels = source.as_raw();
    let crop_x = crop.x as usize;
    let crop_y = crop.y as usize;
    let vertical = Axis::new(source_height, height);
    let horizontal = Axis::new(source_width, width);
    let plan = match HorizontalPlan::build(&horizontal, width, plan_budget, Some(cancellation)) {
        PlanBuild::Ready(plan) => Some(plan),
        PlanBuild::Fallback => None,
        PlanBuild::Cancelled => return None,
    };
    if cancellation.is_cancelled(RenderWork::Boundary, 0) { return None; }
    let output_stride = width as usize;
    if let Some(plan) = plan {
        if let Some(mut row) = try_row_buffer(intermediate_stride) {
            let fast = plan.build_fast(intermediate_stride);
            let mut output = view.buffer_with_dimensions(width, height);
            let output_pixels: &mut [u8] = output.as_mut();
            if height >= PARALLEL_MIN_HEIGHT
                && u64::from(width) * u64::from(height) >= PARALLEL_MIN_PIXELS
                && let Some(flag) = cancellation.parallel_flag()
                && let Some(row_b) = try_row_buffer(intermediate_stride)
            {
                let ok = render_stripes_parallel(
                    source_pixels, source_stride, crop_x, crop_y, &vertical,
                    &plan, fast.as_ref(), output_stride, height,
                    row, row_b, output_pixels, flag,
                );
                return (ok && !flag.load(Ordering::Acquire)).then_some(output);
            }
            let mut weights = Vec::new();
            let mut scratch = Vec::new();
            for output_y in 0..height {
                let first = vertical.weights_cancellable(output_y, &mut weights, &mut scratch, cancellation)? as usize;
                let source_start = (crop_y + first) * source_stride + crop_x;
                write_vertical_row_cancellable(source_pixels, source_stride, source_start, &weights,
                    &mut row, output_y as usize * intermediate_stride, cancellation)?;
                let output_row = output_y as usize * output_stride;
                let out_slice = &mut output_pixels[output_row..output_row + output_stride];
                if let Some(fast) = fast.as_ref() {
                    for first_x in (0..output_stride).step_by(RENDER_PIXEL_BLOCK) {
                        if cancellation.is_cancelled(RenderWork::ResizeHorizontal, output_row + first_x) { return None; }
                        let end_x = (first_x + RENDER_PIXEL_BLOCK).min(output_stride);
                        write_horizontal_fast_span(&row, fast, first_x, end_x, &mut out_slice[first_x..end_x]);
                    }
                    continue;
                }
                let coeffs = plan.coefficients.as_slice();
                for first_x in (0..output_stride).step_by(RENDER_PIXEL_BLOCK) {
                    if cancellation.is_cancelled(RenderWork::ResizeHorizontal, output_row + first_x) { return None; }
                    let end_x = (first_x + RENDER_PIXEL_BLOCK).min(output_stride);
                    for x in first_x..end_x {
                        let column = &plan.columns[x];
                        let len = column.length;
                        let total = if len > WEIGHT_BLOCK {
                            accumulate_long_q15(
                                &row[column.first..column.first + len],
                                &coeffs[column.offset..column.offset + len],
                                cancellation, RenderWork::ResizeHorizontal, output_row + x,
                            )?
                        } else {
                            accumulate_q15_row(
                                &row[column.first..column.first + len],
                                &coeffs[column.offset..column.offset + len],
                            )
                        };
                        out_slice[x] = finish_horizontal_u8(total);
                    }
                }
            }
            return (!cancellation.is_cancelled(RenderWork::Boundary, 0)).then_some(output);
        }
    }

    if cancellation.is_cancelled(RenderWork::Boundary, 0) { return None; }
    let mut intermediate = full_intermediate(intermediate_stride, height);
    let mut weights = Vec::new();
    let mut scratch = Vec::new();
    for output_y in 0..height {
        let first = vertical.weights_cancellable(output_y, &mut weights, &mut scratch, cancellation)? as usize;
        let source_start = (crop_y + first) * source_stride + crop_x;
        let output_row = output_y as usize * intermediate_stride;
        write_vertical_row_cancellable(source_pixels, source_stride, source_start, &weights,
            &mut intermediate[output_row..output_row + intermediate_stride], output_row, cancellation)?;
    }
    drop(weights);
    if cancellation.is_cancelled(RenderWork::Boundary, 0) { return None; }
    let mut output = view.buffer_with_dimensions(width, height);
    let output_pixels: &mut [u8] = output.as_mut();
    let mut weights = Vec::new();
    for output_x in 0..width {
        let first = horizontal.weights_cancellable(output_x, &mut weights, &mut scratch, cancellation)? as usize;
        let len = weights.len();
        for first_y in (0..height as usize).step_by(RENDER_PIXEL_BLOCK) {
            if cancellation.is_cancelled(RenderWork::ResizeHorizontal, output_x as usize * height as usize + first_y) { return None; }
            let end_y = (first_y + RENDER_PIXEL_BLOCK).min(height as usize);
            for y in first_y..end_y {
                let input_row = y * intermediate_stride;
                let slice = &intermediate[input_row + first..input_row + first + len];
                let total = if len > WEIGHT_BLOCK {
                    accumulate_long_q15(slice, &weights, cancellation, RenderWork::ResizeHorizontal,
                        output_x as usize * height as usize + y)?
                } else {
                    accumulate_q15_row(slice, &weights)
                };
                output_pixels[y * output_stride + output_x as usize] = finish_horizontal_u8(total);
            }
        }
    }
    if cancellation.is_cancelled(RenderWork::Boundary, 0) { return None; }
    Some(output)
}

#[allow(clippy::too_many_arguments)]
fn render_stripes_parallel(
    source_pixels: &[u8],
    source_stride: usize,
    crop_x: usize,
    crop_y: usize,
    vertical: &Axis,
    plan: &HorizontalPlan,
    fast: Option<&FastHorizontal>,
    output_stride: usize,
    height: u32,
    mut row_a: Vec<u16>,
    mut row_b: Vec<u16>,
    output_pixels: &mut [u8],
    cancelled: &AtomicBool,
) -> bool {
    let mid = height / 2;
    let (top_out, bot_out) = output_pixels.split_at_mut(mid as usize * output_stride);
    let run_band = |start_y: u32, end_y: u32, row: &mut [u16], out: &mut [u8]| -> bool {
        let mut weights = Vec::new();
        let mut scratch = Vec::new();
        for (local_y, output_y) in (start_y..end_y).enumerate() {
            if local_y & 7 == 0 && cancelled.load(Ordering::Acquire) {
                return false;
            }
            let first = vertical.weights(output_y, &mut weights, &mut scratch) as usize;
            let source_start = (crop_y + first) * source_stride + crop_x;
            write_vertical_row(source_pixels, source_stride, source_start, &weights, row);
            let out_row = local_y * output_stride;
            write_horizontal_planned(row, plan, fast, &mut out[out_row..out_row + output_stride]);
        }
        true
    };
    std::thread::scope(|scope| {
        let bottom = scope.spawn(|| run_band(mid, height, &mut row_b, bot_out));
        let top_ok = run_band(0, mid, &mut row_a, top_out);
        let bot_ok = bottom.join().unwrap_or(false);
        top_ok && bot_ok
    })
}

fn try_row_buffer(width: usize) -> Option<Vec<u16>> {
    #[cfg(test)]
    if streaming_tests::row_reservation_fails() { return None; }
    let mut row = Vec::new();
    row.try_reserve_exact(width).ok()?;
    row.resize(width, 0u16);
    #[cfg(test)]
    streaming_tests::record_intermediate_allocation(&row);
    Some(row)
}

fn full_intermediate(width: usize, height: u32) -> Vec<u16> {
    let length = width.checked_mul(height as usize)
        .expect("Triangle intermediate dimensions exceed the addressable size");
    let intermediate = vec![0u16; length];
    #[cfg(test)]
    streaming_tests::record_intermediate_allocation(&intermediate);
    intermediate
}

#[inline(always)]
fn finish_horizontal_u8(total: u32) -> u8 {
    ((total + HORIZ_ROUND) >> HORIZ_SHIFT) as u8
}

#[derive(Clone, Copy)]
struct FastTap2 {
    first: u32,
    w0: u16,
    w1: u16,
}

#[derive(Clone, Copy)]
struct FastTap3 {
    first: u32,
    w0: u16,
    w1: u16,
    w2: u16,
}

#[derive(Clone, Copy)]
struct FastTap4 {
    first: u32,
    w0: u16,
    w1: u16,
    w2: u16,
    w3: u16,
}

enum FastHorizontal {
    Tap2 { cols: Vec<FastTap2>, row_len: usize },
    Tap3 { cols: Vec<FastTap3>, row_len: usize },
    Tap4 { cols: Vec<FastTap4>, row_len: usize },
}

/// Strip leading and trailing zero Q15 weights while retaining at least one tap.
/// Skipping `sample * 0` terms preserves bit-exact integer accumulation.
#[inline]
fn trim_zero_weights(first: usize, weights: &[u16]) -> (usize, &[u16]) {
    let mut start = 0usize;
    let mut end = weights.len();
    while start + 1 < end && weights[start] == 0 {
        start += 1;
    }
    while end > start + 1 && weights[end - 1] == 0 {
        end -= 1;
    }
    (first + start, &weights[start..end])
}

#[inline]
fn write_horizontal_fast2(row: &[u16], row_len: usize, cols: &[FastTap2], output: &mut [u8]) {
    assert!(row.len() >= row_len);
    let mut col_chunks = cols.chunks_exact(4);
    let mut out_chunks = output.chunks_exact_mut(4);
    for (cc, dst) in (&mut col_chunks).zip(&mut out_chunks) {
        let f0 = cc[0].first as usize;
        let f1 = cc[1].first as usize;
        let f2 = cc[2].first as usize;
        let f3 = cc[3].first as usize;
        // SAFETY: `build_fast` guarantees `first + 2 <= row_len`, and `row.len() >= row_len` was asserted above.
        unsafe {
            let p0 = [*row.get_unchecked(f0), *row.get_unchecked(f1), *row.get_unchecked(f2), *row.get_unchecked(f3)];
            let p1 = [*row.get_unchecked(f0 + 1), *row.get_unchecked(f1 + 1), *row.get_unchecked(f2 + 1), *row.get_unchecked(f3 + 1)];
            let w0 = [cc[0].w0, cc[1].w0, cc[2].w0, cc[3].w0];
            let w1 = [cc[0].w1, cc[1].w1, cc[2].w1, cc[3].w1];
            for i in 0..4 {
                let total = u32::from(p0[i]) * u32::from(w0[i]) + u32::from(p1[i]) * u32::from(w1[i]);
                dst[i] = finish_horizontal_u8(total);
            }
        }
    }
    for (col, dst) in col_chunks.remainder().iter().zip(out_chunks.into_remainder()) {
        let f = col.first as usize;
        // SAFETY: `build_fast` guarantees `first + 2 <= row_len`, and `row.len() >= row_len` was asserted above.
        let total = unsafe {
            u32::from(*row.get_unchecked(f)) * u32::from(col.w0)
                + u32::from(*row.get_unchecked(f + 1)) * u32::from(col.w1)
        };
        *dst = finish_horizontal_u8(total);
    }
}

#[inline]
fn write_horizontal_fast3(row: &[u16], row_len: usize, cols: &[FastTap3], output: &mut [u8]) {
    assert!(row.len() >= row_len);
    let mut col_chunks = cols.chunks_exact(4);
    let mut out_chunks = output.chunks_exact_mut(4);
    for (cc, dst) in (&mut col_chunks).zip(&mut out_chunks) {
        let f0 = cc[0].first as usize;
        let f1 = cc[1].first as usize;
        let f2 = cc[2].first as usize;
        let f3 = cc[3].first as usize;
        // SAFETY: `build_fast` guarantees `first + 3 <= row_len`, and `row.len() >= row_len` was asserted above.
        unsafe {
            let p0 = [*row.get_unchecked(f0), *row.get_unchecked(f1), *row.get_unchecked(f2), *row.get_unchecked(f3)];
            let p1 = [*row.get_unchecked(f0 + 1), *row.get_unchecked(f1 + 1), *row.get_unchecked(f2 + 1), *row.get_unchecked(f3 + 1)];
            let p2 = [*row.get_unchecked(f0 + 2), *row.get_unchecked(f1 + 2), *row.get_unchecked(f2 + 2), *row.get_unchecked(f3 + 2)];
            let w0 = [cc[0].w0, cc[1].w0, cc[2].w0, cc[3].w0];
            let w1 = [cc[0].w1, cc[1].w1, cc[2].w1, cc[3].w1];
            let w2 = [cc[0].w2, cc[1].w2, cc[2].w2, cc[3].w2];
            for i in 0..4 {
                let total = u32::from(p0[i]) * u32::from(w0[i])
                    + u32::from(p1[i]) * u32::from(w1[i])
                    + u32::from(p2[i]) * u32::from(w2[i]);
                dst[i] = finish_horizontal_u8(total);
            }
        }
    }
    for (col, dst) in col_chunks.remainder().iter().zip(out_chunks.into_remainder()) {
        let f = col.first as usize;
        // SAFETY: `build_fast` guarantees `first + 3 <= row_len`, and `row.len() >= row_len` was asserted above.
        let total = unsafe {
            u32::from(*row.get_unchecked(f)) * u32::from(col.w0)
                + u32::from(*row.get_unchecked(f + 1)) * u32::from(col.w1)
                + u32::from(*row.get_unchecked(f + 2)) * u32::from(col.w2)
        };
        *dst = finish_horizontal_u8(total);
    }
}

#[inline]
fn write_horizontal_fast4(row: &[u16], row_len: usize, cols: &[FastTap4], output: &mut [u8]) {
    assert!(row.len() >= row_len);
    let mut col_chunks = cols.chunks_exact(4);
    let mut out_chunks = output.chunks_exact_mut(4);
    for (cc, dst) in (&mut col_chunks).zip(&mut out_chunks) {
        let f0 = cc[0].first as usize;
        let f1 = cc[1].first as usize;
        let f2 = cc[2].first as usize;
        let f3 = cc[3].first as usize;
        // SAFETY: `build_fast` guarantees `first + 4 <= row_len`, and `row.len() >= row_len` was asserted above.
        unsafe {
            let p0 = [*row.get_unchecked(f0), *row.get_unchecked(f1), *row.get_unchecked(f2), *row.get_unchecked(f3)];
            let p1 = [*row.get_unchecked(f0 + 1), *row.get_unchecked(f1 + 1), *row.get_unchecked(f2 + 1), *row.get_unchecked(f3 + 1)];
            let p2 = [*row.get_unchecked(f0 + 2), *row.get_unchecked(f1 + 2), *row.get_unchecked(f2 + 2), *row.get_unchecked(f3 + 2)];
            let p3 = [*row.get_unchecked(f0 + 3), *row.get_unchecked(f1 + 3), *row.get_unchecked(f2 + 3), *row.get_unchecked(f3 + 3)];
            let w0 = [cc[0].w0, cc[1].w0, cc[2].w0, cc[3].w0];
            let w1 = [cc[0].w1, cc[1].w1, cc[2].w1, cc[3].w1];
            let w2 = [cc[0].w2, cc[1].w2, cc[2].w2, cc[3].w2];
            let w3 = [cc[0].w3, cc[1].w3, cc[2].w3, cc[3].w3];
            for i in 0..4 {
                let total = u32::from(p0[i]) * u32::from(w0[i])
                    + u32::from(p1[i]) * u32::from(w1[i])
                    + u32::from(p2[i]) * u32::from(w2[i])
                    + u32::from(p3[i]) * u32::from(w3[i]);
                dst[i] = finish_horizontal_u8(total);
            }
        }
    }
    for (col, dst) in col_chunks.remainder().iter().zip(out_chunks.into_remainder()) {
        let f = col.first as usize;
        // SAFETY: `build_fast` guarantees `first + 4 <= row_len`, and `row.len() >= row_len` was asserted above.
        let total = unsafe {
            u32::from(*row.get_unchecked(f)) * u32::from(col.w0)
                + u32::from(*row.get_unchecked(f + 1)) * u32::from(col.w1)
                + u32::from(*row.get_unchecked(f + 2)) * u32::from(col.w2)
                + u32::from(*row.get_unchecked(f + 3)) * u32::from(col.w3)
        };
        *dst = finish_horizontal_u8(total);
    }
}

#[inline]
fn write_horizontal_fast_span(row: &[u16], fast: &FastHorizontal, first_x: usize, end_x: usize, output: &mut [u8]) {
    match fast {
        FastHorizontal::Tap2 { cols, row_len } => write_horizontal_fast2(row, *row_len, &cols[first_x..end_x], output),
        FastHorizontal::Tap3 { cols, row_len } => write_horizontal_fast3(row, *row_len, &cols[first_x..end_x], output),
        FastHorizontal::Tap4 { cols, row_len } => write_horizontal_fast4(row, *row_len, &cols[first_x..end_x], output),
    }
}

#[inline]
fn write_horizontal_planned(row: &[u16], plan: &HorizontalPlan, fast: Option<&FastHorizontal>, output: &mut [u8]) {
    match fast {
        Some(FastHorizontal::Tap2 { cols, row_len }) => write_horizontal_fast2(row, *row_len, cols, output),
        Some(FastHorizontal::Tap3 { cols, row_len }) => write_horizontal_fast3(row, *row_len, cols, output),
        Some(FastHorizontal::Tap4 { cols, row_len }) => write_horizontal_fast4(row, *row_len, cols, output),
        None => write_horizontal_row(row, plan, output),
    }
}

#[inline]
fn accumulate_q15_row(samples: &[u16], weights: &[u16]) -> u32 {
    let mut total = 0u32;
    for (&s, &w) in samples.iter().zip(weights) {
        total += u32::from(s) * u32::from(w);
    }
    total
}

fn accumulate_long_q15(samples: &[u16], weights: &[u16], cancellation: &RenderCancellation<'_>,
    work: RenderWork, completed: usize) -> Option<u32>
{
    let mut total = 0u32;
    for (s_chunk, w_chunk) in samples.chunks(WEIGHT_BLOCK).zip(weights.chunks(WEIGHT_BLOCK)) {
        if cancellation.is_cancelled(work, completed) { return None; }
        total += accumulate_q15_row(s_chunk, w_chunk);
    }
    Some(total)
}

fn write_horizontal_row(row: &[u16], plan: &HorizontalPlan, output: &mut [u8]) {
    let coeffs = plan.coefficients.as_slice();
    for (column, dst) in plan.columns.iter().zip(output.iter_mut()) {
        let len = column.length;
        let total = accumulate_q15_row(
            &row[column.first..column.first + len],
            &coeffs[column.offset..column.offset + len],
        );
        *dst = finish_horizontal_u8(total);
    }
}

/// Vertical Q15-to-Q7 row accumulation backed by `kindle-dev-kit/c/imaging_neon`
/// on Kindle builds, with an 8-lane chunked pure-Rust fallback for desktop tests.
fn write_vertical_span(source: &[u8], source_stride: usize, source_start: usize,
    weights: &[u16], row: &mut [u16], first_x: usize, end_x: usize)
{
    let (row_offset, weights) = trim_zero_weights(0, weights);
    let source_start = source_start + row_offset * source_stride;
    let dst = &mut row[first_x..end_x];
    let len = end_x - first_x;
    #[cfg(feature = "kindle")]
    {
        if len == 0 {
            return;
        }
        if weights.is_empty() {
            dst.fill(0);
            return;
        }
        let start = source_start + first_x;
        let needed = start + (weights.len() - 1) * source_stride + len;
        assert!(needed <= source.len());
        unsafe extern "C" {
            fn kindle_neon_vert_q15_to_q7_strided(
                out: *mut u16,
                src: *const u8,
                width: usize,
                stride: usize,
                weights: *const u16,
                taps: usize,
            );
        }
        // SAFETY: `needed <= source.len()` guarantees `weights.len()` strided rows
        // of `len` bytes starting at `source.as_ptr().add(start)`, and `dst` has
        // length `len`.
        unsafe {
            kindle_neon_vert_q15_to_q7_strided(
                dst.as_mut_ptr(),
                source.as_ptr().add(start),
                len,
                source_stride,
                weights.as_ptr(),
                weights.len(),
            );
        }
        return;
    }
    #[cfg(not(feature = "kindle"))]
    match weights {
        [w0] => {
            let w0 = u32::from(*w0);
            let r0 = &source[source_start + first_x..source_start + first_x + len];
            let mut c0 = r0.chunks_exact(8);
            let mut cd = dst.chunks_exact_mut(8);
            for (a0, d) in (&mut c0).zip(&mut cd) {
                for i in 0..8 {
                    d[i] = ((u32::from(a0[i]) * w0 + VERT_ROUND) >> VERT_SHIFT) as u16;
                }
            }
            for (&s0, d) in c0.remainder().iter().zip(cd.into_remainder()) {
                *d = ((u32::from(s0) * w0 + VERT_ROUND) >> VERT_SHIFT) as u16;
            }
        }
        [w0, w1] => {
            let s0 = source_start + first_x;
            let s1 = s0 + source_stride;
            let r0 = &source[s0..s0 + len];
            let r1 = &source[s1..s1 + len];
            let (w0, w1) = (u32::from(*w0), u32::from(*w1));
            let mut c0 = r0.chunks_exact(8);
            let mut c1 = r1.chunks_exact(8);
            let mut cd = dst.chunks_exact_mut(8);
            for ((a0, a1), d) in (&mut c0).zip(&mut c1).zip(&mut cd) {
                for i in 0..8 {
                    d[i] = ((u32::from(a0[i]) * w0 + u32::from(a1[i]) * w1 + VERT_ROUND) >> VERT_SHIFT) as u16;
                }
            }
            for ((&p0, &p1), d) in c0.remainder().iter().zip(c1.remainder()).zip(cd.into_remainder()) {
                *d = ((u32::from(p0) * w0 + u32::from(p1) * w1 + VERT_ROUND) >> VERT_SHIFT) as u16;
            }
        }
        [w0, w1, w2] => {
            let s0 = source_start + first_x;
            let s1 = s0 + source_stride;
            let s2 = s1 + source_stride;
            let r0 = &source[s0..s0 + len];
            let r1 = &source[s1..s1 + len];
            let r2 = &source[s2..s2 + len];
            let (w0, w1, w2) = (u32::from(*w0), u32::from(*w1), u32::from(*w2));
            let mut c0 = r0.chunks_exact(8);
            let mut c1 = r1.chunks_exact(8);
            let mut c2 = r2.chunks_exact(8);
            let mut cd = dst.chunks_exact_mut(8);
            for (((a0, a1), a2), d) in (&mut c0).zip(&mut c1).zip(&mut c2).zip(&mut cd) {
                for i in 0..8 {
                    d[i] = ((u32::from(a0[i]) * w0
                        + u32::from(a1[i]) * w1
                        + u32::from(a2[i]) * w2
                        + VERT_ROUND) >> VERT_SHIFT) as u16;
                }
            }
            for (((&p0, &p1), &p2), d) in c0.remainder().iter().zip(c1.remainder()).zip(c2.remainder()).zip(cd.into_remainder()) {
                *d = ((u32::from(p0) * w0 + u32::from(p1) * w1 + u32::from(p2) * w2 + VERT_ROUND) >> VERT_SHIFT) as u16;
            }
        }
        [w0, w1, w2, w3] => {
            let s0 = source_start + first_x;
            let s1 = s0 + source_stride;
            let s2 = s1 + source_stride;
            let s3 = s2 + source_stride;
            let r0 = &source[s0..s0 + len];
            let r1 = &source[s1..s1 + len];
            let r2 = &source[s2..s2 + len];
            let r3 = &source[s3..s3 + len];
            let (w0, w1, w2, w3) = (u32::from(*w0), u32::from(*w1), u32::from(*w2), u32::from(*w3));
            let mut c0 = r0.chunks_exact(8);
            let mut c1 = r1.chunks_exact(8);
            let mut c2 = r2.chunks_exact(8);
            let mut c3 = r3.chunks_exact(8);
            let mut cd = dst.chunks_exact_mut(8);
            for ((((a0, a1), a2), a3), d) in (&mut c0).zip(&mut c1).zip(&mut c2).zip(&mut c3).zip(&mut cd) {
                for i in 0..8 {
                    d[i] = ((u32::from(a0[i]) * w0
                        + u32::from(a1[i]) * w1
                        + u32::from(a2[i]) * w2
                        + u32::from(a3[i]) * w3
                        + VERT_ROUND) >> VERT_SHIFT) as u16;
                }
            }
            for ((((&p0, &p1), &p2), &p3), d) in c0.remainder().iter().zip(c1.remainder())
                .zip(c2.remainder()).zip(c3.remainder()).zip(cd.into_remainder())
            {
                *d = ((u32::from(p0) * w0 + u32::from(p1) * w1 + u32::from(p2) * w2
                    + u32::from(p3) * w3 + VERT_ROUND) >> VERT_SHIFT) as u16;
            }
        }
        _ => {
            let mut acc = [0u32; RENDER_PIXEL_BLOCK];
            let mut sub_start = 0;
            while sub_start < len {
                let sub_len = (len - sub_start).min(RENDER_PIXEL_BLOCK);
                let acc_slice = &mut acc[..sub_len];
                acc_slice.fill(0);
                let base_x = source_start + first_x + sub_start;
                for (offset, &w) in weights.iter().enumerate() {
                    if w == 0 { continue; }
                    let w = u32::from(w);
                    let row_start = base_x + offset * source_stride;
                    for (&p, sum) in source[row_start..row_start + sub_len].iter().zip(acc_slice.iter_mut()) {
                        *sum += u32::from(p) * w;
                    }
                }
                for (&sum, d) in acc_slice.iter().zip(&mut dst[sub_start..sub_start + sub_len]) {
                    *d = ((sum + VERT_ROUND) >> VERT_SHIFT) as u16;
                }
                sub_start += sub_len;
            }
        }
    }
}

fn write_vertical_row(source: &[u8], source_stride: usize, source_start: usize,
    weights: &[u16], row: &mut [u16])
{
    write_vertical_span(source, source_stride, source_start, weights, row, 0, row.len());
}

fn write_vertical_row_cancellable(source: &[u8], source_stride: usize, source_start: usize,
    weights: &[u16], row: &mut [u16], completed: usize, cancellation: &RenderCancellation<'_>) -> Option<()>
{
    let width = row.len();
    if weights.len() <= WEIGHT_BLOCK {
        for first_x in (0..width).step_by(RENDER_PIXEL_BLOCK) {
            if cancellation.is_cancelled(RenderWork::ResizeVertical, completed + first_x) { return None; }
            let end_x = (first_x + RENDER_PIXEL_BLOCK).min(width);
            write_vertical_span(source, source_stride, source_start, weights, row, first_x, end_x);
        }
        return Some(());
    }
    for first_x in (0..width).step_by(RENDER_PIXEL_BLOCK) {
        if cancellation.is_cancelled(RenderWork::ResizeVertical, completed + first_x) { return None; }
        let end_x = (first_x + RENDER_PIXEL_BLOCK).min(width);
        for x in first_x..end_x {
            let mut total = 0u32;
            for (block, w_chunk) in weights.chunks(WEIGHT_BLOCK).enumerate() {
                if cancellation.is_cancelled(RenderWork::ResizeVertical, completed + x) { return None; }
                let base_offset = block * WEIGHT_BLOCK;
                for (i, &w) in w_chunk.iter().enumerate() {
                    if w != 0 {
                        total += u32::from(source[source_start + (base_offset + i) * source_stride + x]) * u32::from(w);
                    }
                }
            }
            row[x] = ((total + VERT_ROUND) >> VERT_SHIFT) as u16;
        }
    }
    Some(())
}

struct HorizontalColumn {
    first: usize,
    offset: usize,
    length: usize,
}

struct HorizontalPlan {
    columns: Vec<HorizontalColumn>,
    coefficients: Vec<u16>,
}

enum PlanBuild {
    Ready(HorizontalPlan),
    Fallback,
    Cancelled,
}

fn plan_bytes(columns: usize, coefficients: usize) -> Option<usize> {
    columns.checked_mul(size_of::<HorizontalColumn>())?
        .checked_add(coefficients.checked_mul(size_of::<u16>())?)
}

fn plan_cancelled(cancellation: Option<&RenderCancellation<'_>>, completed_columns: usize) -> bool {
    cancellation.is_some_and(|value| value.is_cancelled(RenderWork::ResizePlan, completed_columns))
}

impl HorizontalPlan {
    fn build(axis: &Axis, width: u32, budget: usize, cancellation: Option<&RenderCancellation<'_>>) -> PlanBuild {
        if plan_cancelled(cancellation, 0) { return PlanBuild::Cancelled; }
        let column_count = width as usize;
        if plan_bytes(column_count, 0).is_none_or(|bytes| bytes > budget) { return PlanBuild::Fallback; }

        let mut coefficient_count = 0usize;
        for x in 0..width {
            if x > 0 && x as usize % WEIGHT_BLOCK == 0 && plan_cancelled(cancellation, x as usize) {
                return PlanBuild::Cancelled;
            }
            let range = axis.range(x);
            let Some(count) = coefficient_count.checked_add((range.end - range.first) as usize) else {
                return PlanBuild::Fallback;
            };
            if plan_bytes(column_count, count).is_none_or(|bytes| bytes > budget) { return PlanBuild::Fallback; }
            coefficient_count = count;
        }
        if plan_cancelled(cancellation, column_count) { return PlanBuild::Cancelled; }

        let mut plan = Self { columns: Vec::new(), coefficients: Vec::new() };
        if plan.columns.try_reserve_exact(column_count).is_err() { return PlanBuild::Fallback; }
        if plan_bytes(plan.columns.capacity(), coefficient_count).is_none_or(|bytes| bytes > budget) {
            return PlanBuild::Fallback;
        }
        if plan_cancelled(cancellation, column_count) { return PlanBuild::Cancelled; }
        if plan.coefficients.try_reserve_exact(coefficient_count).is_err() { return PlanBuild::Fallback; }
        if plan_bytes(plan.columns.capacity(), plan.coefficients.capacity()).is_none_or(|bytes| bytes > budget) {
            return PlanBuild::Fallback;
        }

        if plan_cancelled(cancellation, 0) { return PlanBuild::Cancelled; }
        let mut scratch = Vec::new();
        for x in 0..width {
            if x > 0 && x as usize % WEIGHT_BLOCK == 0 && plan_cancelled(cancellation, x as usize) {
                return PlanBuild::Cancelled;
            }
            let range = axis.range(x);
            let offset = plan.coefficients.len();
            let Some(end) = offset.checked_add((range.end - range.first) as usize) else {
                return PlanBuild::Fallback;
            };
            if end > coefficient_count || end > plan.coefficients.capacity() { return PlanBuild::Fallback; }
            if axis.append_weights_q15(range, &mut plan.coefficients, &mut scratch, cancellation).is_none() {
                return PlanBuild::Cancelled;
            }
            plan.columns.push(HorizontalColumn {
                first: range.first as usize,
                offset,
                length: plan.coefficients.len() - offset,
            });
        }
        if plan_cancelled(cancellation, column_count) { return PlanBuild::Cancelled; }
        PlanBuild::Ready(plan)
    }

    fn build_fast(&self, row_len: usize) -> Option<FastHorizontal> {
        let max_len = self.columns.iter()
            .map(|c| trim_zero_weights(c.first, &self.coefficients[c.offset..c.offset + c.length]).1.len())
            .max()
            .unwrap_or(0);
        if max_len <= 2 && row_len >= 2 {
            let mut cols = Vec::new();
            cols.try_reserve_exact(self.columns.len()).ok()?;
            let max_first = row_len - 2;
            for c in &self.columns {
                let (first, w) = trim_zero_weights(c.first, &self.coefficients[c.offset..c.offset + c.length]);
                let (first, p) = pad_taps::<2>(first, max_first, w);
                cols.push(FastTap2 { first: first as u32, w0: p[0], w1: p[1] });
            }
            Some(FastHorizontal::Tap2 { cols, row_len })
        } else if max_len <= 3 && row_len >= 3 {
            let mut cols = Vec::new();
            cols.try_reserve_exact(self.columns.len()).ok()?;
            let max_first = row_len - 3;
            for c in &self.columns {
                let (first, w) = trim_zero_weights(c.first, &self.coefficients[c.offset..c.offset + c.length]);
                let (first, p) = pad_taps::<3>(first, max_first, w);
                cols.push(FastTap3 { first: first as u32, w0: p[0], w1: p[1], w2: p[2] });
            }
            Some(FastHorizontal::Tap3 { cols, row_len })
        } else if max_len <= 4 && row_len >= 4 {
            let mut cols = Vec::new();
            cols.try_reserve_exact(self.columns.len()).ok()?;
            let max_first = row_len - 4;
            for c in &self.columns {
                let (first, w) = trim_zero_weights(c.first, &self.coefficients[c.offset..c.offset + c.length]);
                let (first, p) = pad_taps::<4>(first, max_first, w);
                cols.push(FastTap4 { first: first as u32, w0: p[0], w1: p[1], w2: p[2], w3: p[3] });
            }
            Some(FastHorizontal::Tap4 { cols, row_len })
        } else {
            None
        }
    }

    #[cfg(test)]
    fn weights(&self, column: &HorizontalColumn) -> &[u16] {
        &self.coefficients[column.offset..column.offset + column.length]
    }
}

#[inline]
fn pad_taps<const N: usize>(first: usize, max_first: usize, weights: &[u16]) -> (usize, [u16; N]) {
    let mut padded = [0u16; N];
    if first <= max_first {
        for (i, &val) in weights.iter().enumerate() {
            padded[i] = val;
        }
        (first, padded)
    } else {
        let shift = first - max_first;
        for (i, &val) in weights.iter().enumerate() {
            padded[shift + i] = val;
        }
        (max_first, padded)
    }
}

#[derive(Clone, Copy)]
struct AxisRange {
    first: u32,
    end: u32,
    center: f32,
}

struct Axis {
    source_length: u32,
    ratio: f32,
    sampling_ratio: f32,
    support: f32,
}

impl Axis {
    fn new(source_length: u32, target_length: u32) -> Self {
        let ratio = source_length as f32 / target_length as f32;
        let sampling_ratio = if ratio < 1.0 { 1.0 } else { ratio };
        Self { source_length, ratio, sampling_ratio, support: 1.0 * sampling_ratio }
    }

    fn range(&self, output_position: u32) -> AxisRange {
        let center = (output_position as f32 + 0.5) * self.ratio;
        let first = (center - self.support).floor() as i64;
        let first = first.clamp(0, i64::from(self.source_length) - 1) as u32;
        let end = (center + self.support).ceil() as i64;
        let end = end.clamp(i64::from(first) + 1, i64::from(self.source_length)) as u32;
        AxisRange { first, end, center: center - 0.5 }
    }

    /// Return the first source sample and retain exact-sum Q15 weights in order.
    fn weights(&self, output_position: u32, weights: &mut Vec<u16>, scratch: &mut Vec<f32>) -> u32 {
        let range = self.range(output_position);
        weights.clear();
        self.append_weights_q15(range, weights, scratch, None)
            .expect("The default weights have no cancellation source");
        range.first
    }

    fn weights_cancellable(&self, output_position: u32, weights: &mut Vec<u16>, scratch: &mut Vec<f32>,
        cancellation: &RenderCancellation<'_>) -> Option<u32>
    {
        let range = self.range(output_position);
        weights.clear();
        self.append_weights_q15(range, weights, scratch, Some(cancellation))?;
        Some(range.first)
    }

    /// Compute normalized Triangle weights and quantize them via cumulative
    /// rounding to Q15 (`sum == 32768`), preserving exact flat-color mapping
    /// and even weight distribution across arbitrary tap counts.
    fn append_weights_q15(&self, range: AxisRange, weights: &mut Vec<u16>, scratch: &mut Vec<f32>,
        cancellation: Option<&RenderCancellation<'_>>) -> Option<()>
    {
        scratch.clear();
        let mut sum = 0.0f64;
        for block in (range.first..range.end).step_by(WEIGHT_BLOCK) {
            if cancellation.is_some_and(|value| value.is_cancelled(RenderWork::ResizeWeights, (block - range.first) as usize)) {
                return None;
            }
            for input_position in block..block.saturating_add(WEIGHT_BLOCK as u32).min(range.end) {
                let distance = (input_position as f32 - range.center) / self.sampling_ratio;
                let weight = triangle(distance);
                scratch.push(weight);
                sum += f64::from(weight);
            }
        }
        let inv_sum = if sum > 0.0 { f64::from(Q15_SCALE) / sum } else { 0.0 };
        let start = weights.len();
        let mut acc_f = 0.0f64;
        let mut acc_q = 0u32;
        for (block_idx, chunk) in scratch.chunks(WEIGHT_BLOCK).enumerate() {
            if cancellation.is_some_and(|value| value.is_cancelled(RenderWork::ResizeWeights, block_idx * WEIGHT_BLOCK)) {
                return None;
            }
            for &weight in chunk {
                acc_f += f64::from(weight) * inv_sum;
                let target = (acc_f.round() as u32).min(Q15_SCALE);
                let q = target.saturating_sub(acc_q);
                acc_q += q;
                weights.push(q as u16);
            }
        }
        if acc_q < Q15_SCALE && let Some(last) = weights[start..].last_mut() {
            *last = (*last as u32 + (Q15_SCALE - acc_q)) as u16;
        }
        Some(())
    }
}

fn triangle(value: f32) -> f32 {
    if value.abs() < 1.0 { 1.0 - value.abs() } else { 0.0 }
}
