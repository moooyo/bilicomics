use super::*;

use std::{cell::Cell, io::Cursor};

fn fixture() -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::new_luma8(9, 13).write_to(&mut bytes, ImageFormat::Png).unwrap();
    bytes.into_inner()
}

#[test]
fn cancellation_skips_hashing_and_codec_allocation() {
    let bytes = fixture();
    let hashes = identity_computation_count();
    let decodes = decode_attempt_count();
    assert!(validate_image_cancellable(&bytes, None, &|| true).unwrap().is_none());
    assert_eq!(identity_computation_count(), hashes);
    assert_eq!(decode_attempt_count(), decodes);

    let checks = Cell::new(0usize);
    let result = validate_image_cancellable(&bytes, None, &|| {
        let count = checks.get() + 1; checks.set(count); count >= 3
    }).unwrap();
    assert!(result.is_none());
    assert_eq!(identity_computation_count(), hashes);
    assert!(validate_image(&bytes, None).is_ok());
}

#[test]
fn already_cancelled_malformed_input_is_not_reported_as_corruption() {
    assert!(validate_image_cancellable(b"not an image", None, &|| true).unwrap().is_none());
    let error = validate_image(b"not an image", None).unwrap_err();
    assert_eq!(error.kind, IntegrityFailureKind::Corrupt);
}

#[test]
fn an_uncancelled_hook_preserves_validation_policy() {
    let bytes = fixture();
    let checked = validate_image_cancellable(&bytes, None, &|| false).unwrap().unwrap();
    assert_eq!((checked.width, checked.height), (9, 13));
    let error = validate_image_cancellable(&bytes, Some(1), &|| false).unwrap_err();
    assert_eq!(error.kind, IntegrityFailureKind::ResourceLimit);
}

#[test]
fn local_decode_skips_sha256_hashing() {
    let bytes = fixture();
    let hashes = identity_computation_count();
    let (format, extension, decoded) =
        decode_local_image_cancellable_profiled(&bytes, None, &|| false, None)
            .unwrap()
            .unwrap();
    assert_eq!(format, ImageFormat::Png);
    assert_eq!(extension, "png");
    assert_eq!((decoded.width(), decoded.height()), (9, 13));
    assert_eq!(identity_computation_count(), hashes);
}

#[test]
fn committed_local_decode_uses_direct_luma_for_png_and_jpeg_and_respects_cancel() {
    let rgb_png = {
        let mut bytes = Cursor::new(Vec::new());
        let img = image::RgbImage::from_pixel(12, 10, image::Rgb([100, 150, 200]));
        DynamicImage::ImageRgb8(img).write_to(&mut bytes, ImageFormat::Png).unwrap();
        bytes.into_inner()
    };
    let (fmt, ext, decoded) =
        decode_committed_local_image_cancellable_profiled(&rgb_png, None, &|| false, None)
            .unwrap()
            .unwrap();
    assert_eq!((fmt, ext), (ImageFormat::Png, "png"));
    assert_eq!((decoded.width(), decoded.height()), (12, 10));
    assert!(matches!(decoded, DynamicImage::ImageLuma8(_)));
    assert!(
        decode_committed_local_image_cancellable_profiled(&rgb_png, None, &|| true, None)
            .unwrap()
            .is_none()
    );

    let rgb_jpeg = {
        let mut bytes = Cursor::new(Vec::new());
        let img = image::RgbImage::from_pixel(16, 16, image::Rgb([80, 120, 160]));
        DynamicImage::ImageRgb8(img).write_to(&mut bytes, ImageFormat::Jpeg).unwrap();
        bytes.into_inner()
    };
    let (fmt, ext, decoded) =
        decode_committed_local_image_cancellable_profiled(&rgb_jpeg, None, &|| false, None)
            .unwrap()
            .unwrap();
    assert_eq!((fmt, ext), (ImageFormat::Jpeg, "jpg"));
    assert_eq!((decoded.width(), decoded.height()), (16, 16));
    assert!(matches!(decoded, DynamicImage::ImageLuma8(_)));
    assert!(
        decode_committed_local_image_cancellable_profiled(&rgb_jpeg, None, &|| true, None)
            .unwrap()
            .is_none()
    );
}
