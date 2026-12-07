//! Pixel accuracy, clamped crops, metadata preservation, fused painting, and
//! cooperative cancellation for the `kindle_imaging::triangle_q15` adapter.

use std::{cell::Cell, sync::atomic::{AtomicBool, Ordering}};

use image::{GrayImage, Luma, imageops::FilterType};

use super::*;

fn source(width: u32, height: u32, mut random: u64) -> GrayImage {
    GrayImage::from_fn(width, height, |_, _| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        Luma([(random >> 16) as u8])
    })
}

fn assert_image(actual: &GrayImage, expected: &GrayImage) {
    assert_eq!(actual.dimensions(), expected.dimensions());
    assert_eq!(actual.color_space(), expected.color_space());
    assert_eq!(actual.as_raw(), expected.as_raw());
}

fn assert_image_within_one_lsb(actual: &GrayImage, expected: &GrayImage) {
    assert_eq!(actual.dimensions(), expected.dimensions());
    assert_eq!(actual.color_space(), expected.color_space());
    for (idx, (&a, &e)) in actual.as_raw().iter().zip(expected.as_raw()).enumerate() {
        let diff = a.abs_diff(e);
        assert!(diff <= 1, "Q15 pixel drifted by {diff} at {idx}: actual={a} expected={e}");
    }
}

fn compare_paths(source: &GrayImage, crop: SourceRect, width: u32, height: u32) {
    let view = image::imageops::crop_imm(source, crop.x, crop.y, crop.width, crop.height);
    let expected = image::imageops::resize(&*view, width, height, FilterType::Triangle);
    let normal = resize(source, crop, width, height);
    assert_image_within_one_lsb(&normal, &expected);

    let flag = AtomicBool::new(false);
    let checks = Cell::new(0usize);
    let probe = |_: RenderWork, _: usize| checks.set(checks.get() + 1);
    let cancellation = RenderCancellation::with_probe(&flag, &probe);
    let cancellable = resize_cancellable(source, crop, width, height, &cancellation)
        .expect("A false cancellation flag must return the complete image");
    assert!(checks.get() > 0, "Enabled cancellation must exercise real checkpoints");
    assert_image(&cancellable, &normal);
}

#[test]
fn q15_resize_preserves_every_uniform_gray_level() {
    for tone in 0u8..=255 {
        let flat = GrayImage::from_pixel(19, 23, Luma([tone]));
        let resized = resize(&flat, SourceRect::whole(19, 23), 31, 37);
        assert!(resized.as_raw().iter().all(|&p| p == tone), "Uniform tone {tone} drifted during Q15 resize");
    }
}

#[test]
fn uncancelled_paths_match_random_crops_and_metadata() {
    let mut random = 0x7d91_a603_c875_eb42u64;
    for case in 0..64u64 {
        random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
        let width = (random as u32 % 97) + 1;
        let height = ((random >> 32) as u32 % 127) + 1;
        let mut pixels = source(width, height, random);
        let color_space = if case % 2 == 0 {
            image::metadata::Cicp::DISPLAY_P3
        } else {
            image::metadata::Cicp::SRGB_LINEAR
        };
        pixels.set_color_space(color_space).unwrap();
        let x = case as u32 % width;
        let y = case as u32 % height;
        let crop = SourceRect { x, y, width: width - x, height: height - y };
        compare_paths(&pixels, crop, (random as u32 % 131) + 1, ((random >> 32) as u32 % 149) + 1);
    }
}

#[test]
fn uncancelled_paths_match_extreme_ratios_and_copy_cases() {
    for (width, height) in [
        (0, 0), (0, 7), (9, 0), (1, 4093), (4093, 1),
        (3, 4093), (4093, 3), (1023, 17), (17, 1023), (29, 41),
    ] {
        let mut pixels = source(width, height, 0x4093_7311);
        pixels.set_color_space(image::metadata::Cicp::DISPLAY_P3).unwrap();
        for (target_width, target_height) in [(0, 0), (0, 7), (9, 0), (width, height), (1, 1), (17, 31)] {
            compare_paths(&pixels, SourceRect::whole(width, height), target_width, target_height);
        }
    }
}

#[test]
fn clamped_crops_and_empty_origins_match_imageops_reference() {
    let mut pixels = source(37, 53, 0x3753);
    pixels.set_color_space(image::metadata::Cicp::DISPLAY_P3).unwrap();
    for crop in [
        SourceRect { x: 11, y: 7, width: u32::MAX, height: u32::MAX },
        SourceRect { x: 37, y: 0, width: 17, height: 29 },
        SourceRect { x: 0, y: 53, width: 17, height: 29 },
        SourceRect { x: u32::MAX, y: u32::MAX, width: 17, height: 29 },
    ] {
        for (width, height) in [(1, 1), (26, 46), (71, 83), (0, 7)] {
            compare_paths(&pixels, crop, width, height);
        }
    }
}

#[test]
fn cancellation_during_resize_never_returns_a_partial_image() {
    let pixels = source(361, 517, 0x361517);
    let flag = AtomicBool::new(false);
    let stopped_at = Cell::new(0usize);
    let probe = |work, completed| {
        if work == RenderWork::ResizeHorizontal && completed == 2 {
            stopped_at.set(completed);
            flag.store(true, Ordering::Release);
        }
    };
    let cancellation = RenderCancellation::with_probe(&flag, &probe);
    assert!(resize_cancellable(&pixels, SourceRect::whole(361, 517), 400, 600, &cancellation).is_none());
    assert_eq!(stopped_at.get(), 2);
}

#[test]
fn cancellation_at_the_output_boundary_returns_no_image() {
    let pixels = source(73, 91, 0x7391);
    let flag = AtomicBool::new(false);
    let resize_started = Cell::new(false);
    let probe = |work, _| {
        if work == RenderWork::ResizeHorizontal {
            resize_started.set(true);
        }
        if work == RenderWork::Boundary && resize_started.get() {
            flag.store(true, Ordering::Release);
        }
    };
    let cancellation = RenderCancellation::with_probe(&flag, &probe);
    assert!(resize_cancellable(&pixels, SourceRect::whole(73, 91), 83, 109, &cancellation).is_none());
    assert!(resize_started.get());
    assert!(flag.load(Ordering::Acquire));
}

#[test]
fn disabled_cancellation_uses_default_path_without_checkpoint_calls() {
    let pixels = source(73, 91, 0x7391);
    let probe = |_: RenderWork, _: usize| panic!("The disabled path must not execute cancellation checkpoints");
    let cancellation = RenderCancellation { flag: None, probe: Some(&probe) };
    let crop = SourceRect { x: 7, y: 11, width: 61, height: 73 };
    let expected = resize(&pixels, crop, 83, 109);
    let actual = resize_cancellable(&pixels, crop, 83, 109, &cancellation).unwrap();
    assert_image(&actual, &expected);
}

#[test]
fn full_page_downscale_and_upscale_match_between_serial_and_cancellable_paths() {
    for (sw, sh, dw, dh, seed) in [
        (992, 1320, 768, 1024, 0x2400_3200),
        (600, 900, 930, 1240, 0x1200_1800),
    ] {
        let pixels = source(sw, sh, seed);
        let crop = SourceRect::whole(sw, sh);
        let normal = resize(&pixels, crop, dw, dh);
        let flag = AtomicBool::new(false);
        let cancellable = resize_cancellable(&pixels, crop, dw, dh, &RenderCancellation::for_flag(&flag)).unwrap();
        assert_image(&cancellable, &normal);

        let cancelled = AtomicBool::new(true);
        assert!(resize_cancellable(&pixels, crop, dw, dh, &RenderCancellation::for_flag(&cancelled)).is_none());
    }
}

#[test]
fn fused_resize_and_paint_preserves_keep_resized_dark_pixels_and_cancellation() {
    let pixels = source(191, 257, 0x191_257);
    let crop = SourceRect { x: 11, y: 13, width: 173, height: 229 };
    let (dw, dh) = (120u32, 160u32);
    let (stride, left, top) = (140usize, 10usize, 12usize);
    let expected = resize(&pixels, crop, dw, dh);

    let mut canvas = vec![0xffu8; stride * (top + dh as usize + 8)];
    let flag = AtomicBool::new(false);
    let outcome = resize_and_paint_luma_cancellable(
        &pixels,
        crop,
        dw,
        dh,
        &mut canvas,
        stride,
        left,
        top,
        true,
        &RenderCancellation::for_flag(&flag),
        |_y, src_row, dst_row| {
            let mut dark = 0u64;
            for (&s, d) in src_row.iter().zip(dst_row.iter_mut()) {
                let q = s & 0xf0;
                *d = q;
                if q < 128 {
                    dark += 1;
                }
            }
            dark
        },
    );
    let FusedResizeLuma::Ready { resized, dark_pixels } = outcome else {
        panic!("expected FusedResizeLuma::Ready");
    };
    let retained = resized.expect("keep_resized=true must return GrayImage");
    assert_eq!(retained.dimensions(), expected.dimensions());
    assert_eq!(retained.as_raw(), expected.as_raw());
    let expected_dark = expected.as_raw().iter().filter(|&&p| (p & 0xf0) < 128).count() as u64;
    assert_eq!(dark_pixels, expected_dark);

    // Mid-stream cancellation returns FusedResizeLuma::Cancelled.
    let cancel_flag = AtomicBool::new(false);
    let probe = |work, completed| {
        if work == RenderWork::ResizeHorizontal && completed == 2 {
            cancel_flag.store(true, Ordering::Release);
        }
    };
    let mut canvas2 = vec![0xffu8; stride * (top + dh as usize + 8)];
    let cancelled = resize_and_paint_luma_cancellable(
        &pixels,
        crop,
        dw,
        dh,
        &mut canvas2,
        stride,
        left,
        top,
        true,
        &RenderCancellation::with_probe(&cancel_flag, &probe),
        |_y, src_row, dst_row| {
            dst_row.copy_from_slice(src_row);
            0
        },
    );
    assert!(matches!(cancelled, FusedResizeLuma::Cancelled));
    assert!(cancel_flag.load(Ordering::Acquire));
}
