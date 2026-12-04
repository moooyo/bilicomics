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
