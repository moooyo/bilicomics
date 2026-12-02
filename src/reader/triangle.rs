//! Single-channel Q15 fixed-point specialization of separable Triangle resize.
//!
//! Sampling coordinates and normalized Triangle weights match image 0.25.10's
//! separable filter (see `vendor/image-triangle-reference-0.25.10/`), quantized
//! to exact-sum Q15 (`32768`) integer weights with a Q7 (`u16`) vertical
//! intermediate. Uniform colors map identically (`0..=255`), every pixel stays
//! within 1 LSB of the f32 reference, and all planned, fallback, and
//! cancellable paths produce bit-for-bit identical output.

use std::mem::size_of;

use image::{GenericImageView, GrayImage, imageops::FilterType};

use super::{RENDER_COPY_BLOCK_BYTES, RENDER_PIXEL_BLOCK, RenderCancellation, RenderWork, SourceRect};

const WEIGHT_BLOCK: usize = 64;
const Q15_SCALE: u32 = 1 << 15;
const VERT_ROUND: u32 = 1 << 7;
const VERT_SHIFT: u32 = 8;
const HORIZ_ROUND: u32 = 1 << 21;
const HORIZ_SHIFT: u32 = 22;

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
            let fast3 = plan.build_fast3(intermediate_stride);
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
                if let Some(cols) = fast3.as_deref() {
                    write_horizontal_fast3(&row, cols, out_slice);
                } else {
                    write_horizontal_row(&row, &plan, out_slice);
                }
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
            let fast3 = plan.build_fast3(intermediate_stride);
            let mut output = view.buffer_with_dimensions(width, height);
            let output_pixels: &mut [u8] = output.as_mut();
            let mut weights = Vec::new();
            let mut scratch = Vec::new();
            for output_y in 0..height {
                let first = vertical.weights_cancellable(output_y, &mut weights, &mut scratch, cancellation)? as usize;
                let source_start = (crop_y + first) * source_stride + crop_x;
                write_vertical_row_cancellable(source_pixels, source_stride, source_start, &weights,
                    &mut row, output_y as usize * intermediate_stride, cancellation)?;
                let output_row = output_y as usize * output_stride;
                let out_slice = &mut output_pixels[output_row..output_row + output_stride];
                if let Some(cols) = fast3.as_deref() {
                    for first_x in (0..output_stride).step_by(RENDER_PIXEL_BLOCK) {
                        if cancellation.is_cancelled(RenderWork::ResizeHorizontal, output_row + first_x) { return None; }
                        let end_x = (first_x + RENDER_PIXEL_BLOCK).min(output_stride);
                        write_horizontal_fast3(&row, &cols[first_x..end_x], &mut out_slice[first_x..end_x]);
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
                        let total = if len == 2 {
                            let f = column.first;
                            let o = column.offset;
                            u32::from(row[f]) * u32::from(coeffs[o])
                                + u32::from(row[f + 1]) * u32::from(coeffs[o + 1])
                        } else if len == 3 {
                            let f = column.first;
                            let o = column.offset;
                            u32::from(row[f]) * u32::from(coeffs[o])
                                + u32::from(row[f + 1]) * u32::from(coeffs[o + 1])
                                + u32::from(row[f + 2]) * u32::from(coeffs[o + 2])
                        } else if len == 1 {
                            u32::from(row[column.first]) * u32::from(coeffs[column.offset])
                        } else if len > WEIGHT_BLOCK {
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
struct FastTap3 {
    first: u32,
    w0: u16,
    w1: u16,
    w2: u16,
}

#[inline]
fn write_horizontal_fast3(row: &[u16], cols: &[FastTap3], output: &mut [u8]) {
    for (col, dst) in cols.iter().zip(output.iter_mut()) {
        let f = col.first as usize;
        if let Some(&[r0, r1, r2]) = row.get(f..f + 3) {
            let total = u32::from(r0) * u32::from(col.w0)
                + u32::from(r1) * u32::from(col.w1)
                + u32::from(r2) * u32::from(col.w2);
            *dst = finish_horizontal_u8(total);
        }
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
        let total = if len == 2 {
            let f = column.first;
            let o = column.offset;
            u32::from(row[f]) * u32::from(coeffs[o])
                + u32::from(row[f + 1]) * u32::from(coeffs[o + 1])
        } else if len == 3 {
            let f = column.first;
            let o = column.offset;
            u32::from(row[f]) * u32::from(coeffs[o])
                + u32::from(row[f + 1]) * u32::from(coeffs[o + 1])
                + u32::from(row[f + 2]) * u32::from(coeffs[o + 2])
        } else if len == 1 {
            u32::from(row[column.first]) * u32::from(coeffs[column.offset])
        } else {
            accumulate_q15_row(
                &row[column.first..column.first + len],
                &coeffs[column.offset..column.offset + len],
            )
        };
        *dst = finish_horizontal_u8(total);
    }
}

fn write_vertical_span(source: &[u8], source_stride: usize, source_start: usize,
    weights: &[u16], row: &mut [u16], first_x: usize, end_x: usize)
{
    let dst = &mut row[first_x..end_x];
    let len = end_x - first_x;
    match weights {
        [w0] => {
            let w0 = u32::from(*w0);
            let r0 = &source[source_start + first_x..source_start + first_x + len];
            for (&s0, d) in r0.iter().zip(dst.iter_mut()) {
                *d = ((u32::from(s0) * w0 + VERT_ROUND) >> VERT_SHIFT) as u16;
            }
        }
        [w0, w1] => {
            let (w0, w1) = (u32::from(*w0), u32::from(*w1));
            let s0 = source_start + first_x;
            let s1 = s0 + source_stride;
            let r0 = &source[s0..s0 + len];
            let r1 = &source[s1..s1 + len];
            for ((&p0, &p1), d) in r0.iter().zip(r1).zip(dst.iter_mut()) {
                *d = ((u32::from(p0) * w0 + u32::from(p1) * w1 + VERT_ROUND) >> VERT_SHIFT) as u16;
            }
        }
        [w0, w1, w2] => {
            let (w0, w1, w2) = (u32::from(*w0), u32::from(*w1), u32::from(*w2));
            let s0 = source_start + first_x;
            let s1 = s0 + source_stride;
            let s2 = s1 + source_stride;
            let r0 = &source[s0..s0 + len];
            let r1 = &source[s1..s1 + len];
            let r2 = &source[s2..s2 + len];
            for (((&p0, &p1), &p2), d) in r0.iter().zip(r1).zip(r2).zip(dst.iter_mut()) {
                *d = ((u32::from(p0) * w0 + u32::from(p1) * w1 + u32::from(p2) * w2 + VERT_ROUND) >> VERT_SHIFT) as u16;
            }
        }
        _ => {
            // Sequential row-major accumulation over each source row for cache locality.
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

    fn build_fast3(&self, row_len: usize) -> Option<Vec<FastTap3>> {
        if row_len < 3 || !self.columns.iter().all(|c| c.length <= 3) {
            return None;
        }
        let mut cols = Vec::new();
        cols.try_reserve_exact(self.columns.len()).ok()?;
        let max_first = row_len - 3;
        for c in &self.columns {
            let w = &self.coefficients[c.offset..c.offset + c.length];
            let (first, w0, w1, w2) = if c.first <= max_first {
                (
                    c.first,
                    w.first().copied().unwrap_or(0),
                    w.get(1).copied().unwrap_or(0),
                    w.get(2).copied().unwrap_or(0),
                )
            } else {
                let shift = c.first - max_first;
                let mut padded = [0u16; 3];
                for (i, &val) in w.iter().enumerate() {
                    padded[shift + i] = val;
                }
                (max_first, padded[0], padded[1], padded[2])
            };
            cols.push(FastTap3 { first: first as u32, w0, w1, w2 });
        }
        Some(cols)
    }

    #[cfg(test)]
    fn weights(&self, column: &HorizontalColumn) -> &[u16] {
        &self.coefficients[column.offset..column.offset + column.length]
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
