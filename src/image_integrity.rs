//! Bounded image validation and decoding shared by acquisition and reading.
//!
//! Untrusted network inputs are decoded and hashed with SHA-256 once on acquisition.
//! Already-committed local pages are decoded directly with the same memory and
//! format bounds without recomputing SHA-256.

use std::{
    io::{Cursor, Read},
    ops::Deref,
};

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use kindle_imaging::admission::{
    ImageAdmissionError, ImageAdmissionLimits, validate_dimensions, validate_encoded_len,
};
use ring::digest::{SHA256, digest as ring_digest};

mod jpeg;
pub(crate) mod profile;

use crate::performance::StageMap;

pub(crate) const MAX_ENCODED_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_SOURCE_PIXELS: u64 = 32_000_000;
pub(crate) const MAX_DECODE_ALLOCATION: u64 = 128 * 1024 * 1024;

const MAX_CONTAINER_CHUNKS: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IntegrityFailureKind {
    Corrupt,
    ResourceLimit,
    Unsupported,
}

#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
#[error("{code}")]
pub(crate) struct IntegrityError {
    pub(crate) kind: IntegrityFailureKind,
    pub(crate) code: &'static str,
}

/// Read-only validated image metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImageMetadata {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) format: ImageFormat,
    pub(crate) extension: &'static str,
    pub(crate) sha256: String,
    pub(crate) byte_len: u64,
}

/// Validated image identity. Deref permits field reads without mutation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ValidatedImage(ImageMetadata);

impl Deref for ValidatedImage {
    type Target = ImageMetadata;
    fn deref(&self) -> &Self::Target { &self.0 }
}

impl ValidatedImage {
    pub(crate) fn from_verified(
        width: u32, height: u32, format: ImageFormat, extension: &'static str,
        sha256: String, byte_len: u64,
    ) -> Self {
        Self(ImageMetadata { width, height, format, extension, sha256, byte_len })
    }

    pub(crate) fn sha256(&self) -> &str { &self.0.sha256 }
    pub(crate) fn byte_len(&self) -> u64 { self.0.byte_len }
    pub(crate) fn width(&self) -> u32 { self.0.width }
    pub(crate) fn height(&self) -> u32 { self.0.height }
}

pub(crate) type DecodedImageProof = ValidatedImage;

#[derive(Clone, Copy, Debug)]
pub(super) struct Fault {
    kind: IntegrityFailureKind,
    code: &'static str,
}

impl Fault {
    pub(super) fn corrupt(code: &'static str) -> Self { Self { kind: IntegrityFailureKind::Corrupt, code } }
    pub(super) fn resource(code: &'static str) -> Self { Self { kind: IntegrityFailureKind::ResourceLimit, code } }
    pub(super) fn unsupported(code: &'static str) -> Self { Self { kind: IntegrityFailureKind::Unsupported, code } }

    fn into_error(self) -> IntegrityError {
        IntegrityError { kind: self.kind, code: self.code }
    }
}

#[cfg(test)]
thread_local! { static DECODE_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[cfg(test)]
thread_local! { static IDENTITY_COMPUTATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[cfg(test)]
pub(crate) fn identity_computation_count() -> usize { IDENTITY_COMPUTATIONS.with(std::cell::Cell::get) }

#[inline]
pub(crate) fn record_identity_computation() {
    #[cfg(test)]
    IDENTITY_COMPUTATIONS.with(|count| count.set(count.get().saturating_add(1)));
}

/// Compute a raw 32-byte SHA-256 digest using `ring`.
pub(crate) fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = ring_digest(&SHA256, bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// Compute a lowercase hex SHA-256 digest using `ring`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    format_sha256_hex(ring_digest(&SHA256, bytes).as_ref())
}

/// Format a 32-byte SHA-256 digest as lowercase hexadecimal without per-byte `format!`.
pub(crate) fn format_sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn record_decode_attempt() {
    #[cfg(test)]
    DECODE_ATTEMPTS.with(|attempts| attempts.set(attempts.get().saturating_add(1)));
}

#[cfg(test)]
pub(crate) fn decode_attempt_count() -> usize { DECODE_ATTEMPTS.with(std::cell::Cell::get) }

/// Validate a complete static image and compute its SHA-256 digest once on success.
#[cfg(test)]
pub(crate) fn validate_image(encoded: &[u8], max_pixels: Option<u64>) -> Result<ValidatedImage, IntegrityError> {
    Ok(validate_image_cancellable(encoded, max_pixels, &|| false)?
        .expect("an uncancelled validation must not return cancellation"))
}

/// Validate a complete static image from untrusted input, hashing only after decoding succeeds.
pub(crate) fn validate_image_cancellable(
    encoded: &[u8], max_pixels: Option<u64>, is_cancelled: &dyn Fn() -> bool,
) -> Result<Option<ValidatedImage>, IntegrityError> {
    let Some((format, extension, decoded)) =
        decode_local_image_cancellable_profiled(encoded, max_pixels, is_cancelled, None)?
    else {
        return Ok(None);
    };
    let (width, height) = (decoded.width(), decoded.height());
    drop(decoded);
    if is_cancelled() { return Ok(None); }
    record_identity_computation();
    let digest = sha256_hex(encoded);
    if is_cancelled() { return Ok(None); }
    Ok(Some(ValidatedImage::from_verified(width, height, format, extension, digest, encoded.len() as u64)))
}

/// Decode pixels using the same bounded acceptance rules as download validation.
#[cfg(test)]
pub(crate) fn decode_image(encoded: &[u8], max_pixels: Option<u64>)
    -> Result<(ValidatedImage, DynamicImage), IntegrityError>
{
    let (format, extension, decoded) =
        decode_local_image_cancellable_profiled(encoded, max_pixels, &|| false, None)?
            .expect("an uncancelled decode must not return cancellation");
    record_identity_computation();
    let digest = sha256_hex(encoded);
    let proof = ValidatedImage::from_verified(
        decoded.width(), decoded.height(), format, extension, digest, encoded.len() as u64,
    );
    Ok((proof, decoded))
}

#[cfg(test)]
pub(crate) enum ReusableImage<T> {
    Reused(T),
    Decoded(DynamicImage),
}

/// Decode a raw-path image with optional cache reuse keyed by content digest.
#[cfg(test)]
pub(crate) fn decode_image_with_reuse<T>(
    encoded: &[u8], max_pixels: Option<u64>,
    find: impl FnOnce(&str) -> Option<(ValidatedImage, T)>,
) -> Result<(ValidatedImage, ReusableImage<T>), IntegrityError> {
    decode_image_with_reuse_profiled(encoded, max_pixels, find, None)
}

#[cfg(test)]
pub(crate) fn decode_image_with_reuse_profiled<T>(
    encoded: &[u8], max_pixels: Option<u64>,
    find: impl FnOnce(&str) -> Option<(ValidatedImage, T)>,
    mut timing: Option<&mut StageMap>,
) -> Result<(ValidatedImage, ReusableImage<T>), IntegrityError> {
    let (digest, byte_len) = profile::measure(&mut timing, "source_hash", || input_identity(encoded), Result::is_ok)?;
    let reusable = profile::measure(&mut timing, "source_cache_lookup", || find(&digest), |_| true);
    if let Some((proof, pixels)) = reusable {
        if proof.sha256() == digest && proof.byte_len() == byte_len {
            profile::measure(&mut timing, "integrity_validation",
                || check_policy(proof.width(), proof.height(), max_pixels), Result::is_ok)
                .map_err(Fault::into_error)?;
            return Ok((proof, ReusableImage::Reused(pixels)));
        }
    }
    let (format, extension, decoded) =
        decode_local_image_cancellable_profiled(encoded, max_pixels, &|| false, timing)?
            .expect("an uncancelled decode must not return cancellation");
    let proof = ValidatedImage::from_verified(decoded.width(), decoded.height(), format, extension, digest, byte_len);
    Ok((proof, ReusableImage::Decoded(decoded)))
}

/// Decode an image with bounded format, dimension, and memory checks without hashing.
pub(crate) fn decode_local_image_cancellable_profiled(
    encoded: &[u8], max_pixels: Option<u64>, is_cancelled: &dyn Fn() -> bool,
    timing: Option<&mut StageMap>,
) -> Result<Option<(ImageFormat, &'static str, DynamicImage)>, IntegrityError> {
    decode_image_cancellable_profiled_inner(encoded, max_pixels, is_cancelled, timing, false)
}

/// Decode an already-committed local reader page using direct-to-luma fast paths
/// (`turbo-jpeg` and streaming `png-luma` backed by `PIXEL_BUFFER_POOL`), while
/// keeping strict untrusted download validation at acquisition time.
#[cfg(test)]
pub(crate) fn decode_committed_local_image_cancellable_profiled(
    encoded: &[u8], max_pixels: Option<u64>, is_cancelled: &dyn Fn() -> bool,
    timing: Option<&mut StageMap>,
) -> Result<Option<(ImageFormat, &'static str, DynamicImage)>, IntegrityError> {
    decode_image_cancellable_profiled_inner(encoded, max_pixels, is_cancelled, timing, true)
}

fn decode_image_cancellable_profiled_inner(
    encoded: &[u8], max_pixels: Option<u64>, is_cancelled: &dyn Fn() -> bool,
    mut timing: Option<&mut StageMap>, committed_local: bool,
) -> Result<Option<(ImageFormat, &'static str, DynamicImage)>, IntegrityError> {
    let result = (|| -> Result<Option<(ImageFormat, &'static str, DynamicImage)>, Fault> {
        if is_cancelled() { return Ok(None); }
        check_encoded_len(encoded)?;
        record_decode_attempt();
        let (format, extension) = profile::measure(&mut timing, "integrity_validation", || {
            let format = image::guess_format(encoded).map_err(|_| Fault::corrupt("image_format_invalid"))?;
            let extension = match format {
                ImageFormat::Png => "png", ImageFormat::Jpeg => "jpg",
                ImageFormat::WebP => "webp", ImageFormat::Gif => "gif",
                _ => return Err(Fault::unsupported("image_format_unsupported")),
            };
            Ok((format, extension))
        }, Result::is_ok)?;
        let decoded = match format {
            ImageFormat::Jpeg => {
                let Some(decoded) = profile::measure(&mut timing, "decode", || {
                    if committed_local {
                        jpeg::decode_committed_jpeg_cancellable(encoded, max_pixels, is_cancelled)
                    } else {
                        jpeg::decode_jpeg_cancellable(encoded, is_cancelled)
                    }
                }, |result| matches!(result, Ok(Some(_))))? else { return Ok(None); };
                decoded
            }
            ImageFormat::Gif => {
                let Some(decoded) = profile::measure(&mut timing, "decode",
                    || decode_gif_cancellable(encoded, max_pixels, is_cancelled),
                    |result| matches!(result, Ok(Some(_))))? else { return Ok(None); };
                decoded
            }
            ImageFormat::Png => {
                if is_cancelled() { return Ok(None); }
                if committed_local {
                    let maximum = max_pixels.unwrap_or(MAX_SOURCE_PIXELS).min(MAX_SOURCE_PIXELS);
                    let limits = ImageAdmissionLimits {
                        max_encoded_bytes: MAX_ENCODED_BYTES as usize,
                        max_width: u32::MAX,
                        max_height: u32::MAX,
                        max_pixels: maximum,
                        max_decoded_bytes: MAX_DECODE_ALLOCATION as usize,
                    };
                    let pool = crate::reader::resources::pixel_buffer_pool();
                    let streamed = profile::measure(&mut timing, "decode", || {
                        match kindle_imaging::decode_png_direct_luma_with_cancel(
                            encoded,
                            limits,
                            Some(pool),
                            is_cancelled,
                        ) {
                            Ok((width, height, pixels)) => {
                                let gray = image::GrayImage::from_raw(width, height, pixels)
                                    .ok_or_else(|| Fault::corrupt("image_decode_failed"))?;
                                Ok(Some(Some(DynamicImage::ImageLuma8(gray))))
                            }
                            Err(kindle_imaging::PngDecodeError::Cancelled) => Ok(None),
                            Err(kindle_imaging::PngDecodeError::Unsupported) => Ok(Some(None)),
                            Err(kindle_imaging::PngDecodeError::LimitExceeded(_)) => {
                                Err(Fault::resource("image_decode_allocation_limit"))
                            }
                            Err(kindle_imaging::PngDecodeError::Invalid(_)) => {
                                Err(Fault::corrupt("image_decode_invalid"))
                            }
                        }
                    }, |result| matches!(result, Ok(Some(Some(_)))))?;
                    match streamed {
                        None => return Ok(None),
                        Some(Some(decoded)) => decoded,
                        Some(None) => {
                            let (width, height) = profile::measure(&mut timing, "integrity_validation",
                                || validate_png_container(encoded, max_pixels), Result::is_ok)?;
                            if is_cancelled() { return Ok(None); }
                            let decoded = profile::measure(&mut timing, "decode",
                                || decode_pixels(encoded, ImageFormat::Png), Result::is_ok)?;
                            if decoded.width() != width || decoded.height() != height {
                                return Err(Fault::corrupt("image_geometry_changed"));
                            }
                            decoded
                        }
                    }
                } else {
                    let (width, height) = profile::measure(&mut timing, "integrity_validation",
                        || validate_png_container(encoded, max_pixels), Result::is_ok)?;
                    if is_cancelled() { return Ok(None); }
                    let decoded = profile::measure(&mut timing, "decode",
                        || decode_pixels(encoded, ImageFormat::Png), Result::is_ok)?;
                    if decoded.width() != width || decoded.height() != height {
                        return Err(Fault::corrupt("image_geometry_changed"));
                    }
                    decoded
                }
            }
            ImageFormat::WebP => {
                if is_cancelled() { return Ok(None); }
                let (width, height, decoder) = profile::measure(&mut timing, "integrity_validation", || {
                    validate_webp(encoded)?;
                    let mut reader = ImageReader::with_format(Cursor::new(encoded), ImageFormat::WebP);
                    reader.limits(decode_limits());
                    let decoder = reader.into_decoder().map_err(decoder_fault)?;
                    let (width, height) = decoder.dimensions();
                    check_policy(width, height, max_pixels)?;
                    if decoder.total_bytes() > MAX_DECODE_ALLOCATION {
                        return Err(Fault::resource("image_decode_allocation_limit"));
                    }
                    Ok((width, height, decoder))
                }, Result::is_ok)?;
                if is_cancelled() { return Ok(None); }
                profile::measure(&mut timing, "decode", || {
                    match kindle_imaging::decode_webp_direct_luma(
                        encoded,
                        width as usize,
                        height as usize,
                        MAX_DECODE_ALLOCATION as usize,
                    ) {
                        Ok(Some((w, h, pixels))) if w == width && h == height => {
                            let gray = image::GrayImage::from_raw(w, h, pixels)
                                .ok_or_else(|| Fault::corrupt("image_decode_failed"))?;
                            Ok(DynamicImage::ImageLuma8(gray))
                        }
                        Ok(Some(_)) => Err(Fault::corrupt("image_geometry_changed")),
                        Ok(None) => DynamicImage::from_decoder(decoder).map_err(decoder_fault),
                        Err(kindle_imaging::WebpDecodeError::DimensionLimit) => {
                            Err(Fault::resource("image_pixel_limit"))
                        }
                        Err(kindle_imaging::WebpDecodeError::AllocationLimit) => {
                            Err(Fault::resource("image_decode_allocation_limit"))
                        }
                        Err(kindle_imaging::WebpDecodeError::Decode(_)) => {
                            Err(Fault::corrupt("image_decode_failed"))
                        }
                    }
                }, Result::is_ok)?
            }
            _ => unreachable!(),
        };
        if is_cancelled() { return Ok(None); }
        profile::measure(&mut timing, "integrity_validation",
            || check_policy(decoded.width(), decoded.height(), max_pixels), Result::is_ok)?;
        Ok(Some((format, extension, decoded)))
    })();
    result.map_err(Fault::into_error)
}

fn check_encoded_len(encoded: &[u8]) -> Result<u64, Fault> {
    validate_encoded_len(encoded.len(), MAX_ENCODED_BYTES as usize).map_err(|error| match error {
        ImageAdmissionError::EmptyEncodedData => Fault::corrupt("image_empty"),
        _ => Fault::resource("image_size_limit"),
    })?;
    Ok(encoded.len() as u64)
}

#[cfg(test)]
fn input_identity(encoded: &[u8]) -> Result<(String, u64), IntegrityError> {
    let byte_len = check_encoded_len(encoded).map_err(Fault::into_error)?;
    record_identity_computation();
    Ok((sha256_hex(encoded), byte_len))
}

fn check_policy(width: u32, height: u32, max_pixels: Option<u64>) -> Result<(), Fault> {
    let maximum = max_pixels.unwrap_or(MAX_SOURCE_PIXELS).min(MAX_SOURCE_PIXELS);
    let limits = ImageAdmissionLimits {
        max_encoded_bytes: MAX_ENCODED_BYTES as usize,
        max_width: u32::MAX,
        max_height: u32::MAX,
        max_pixels: maximum,
        max_decoded_bytes: usize::MAX,
    };
    validate_dimensions(width, height, 1, &limits)
        .map(|_| ())
        .map_err(|error| match error {
            ImageAdmissionError::ZeroDimension { .. } => Fault::corrupt("image_dimensions_invalid"),
            _ => Fault::resource("image_pixel_limit"),
        })
}

fn decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = None;
    limits.max_image_height = None;
    limits.max_alloc = Some(MAX_DECODE_ALLOCATION);
    limits
}

fn decode_pixels(encoded: &[u8], format: ImageFormat) -> Result<DynamicImage, Fault> {
    let mut reader = ImageReader::with_format(Cursor::new(encoded), format);
    reader.limits(decode_limits());
    reader.decode().map_err(decoder_fault)
}

fn decoder_fault(error: image::ImageError) -> Fault {
    match error {
        image::ImageError::Limits(_) => Fault::resource("image_decode_allocation_limit"),
        image::ImageError::Unsupported(_) => Fault::unsupported("image_decode_unsupported"),
        _ => Fault::corrupt("image_decode_invalid"),
    }
}

/// Lightweight PNG chunk-boundary preflight (header dimensions, allocation
/// limit, animation rejection, contiguous IDAT, clean IEND at EOF). Chunk CRCs
/// and zlib decompression are validated once by the PNG decoder itself.
fn validate_png_container(encoded: &[u8], max_pixels: Option<u64>) -> Result<(u32, u32), Fault> {
    if !encoded.starts_with(b"\x89PNG\r\n\x1a\n") { return Err(Fault::corrupt("png_signature_invalid")); }
    let mut position = 8usize;
    let mut chunks = 0usize;
    let mut saw_idat = false;
    let mut ended_idat = false;
    let mut dimensions = None;
    while position < encoded.len() {
        chunks += 1;
        if chunks > MAX_CONTAINER_CHUNKS { return Err(Fault::resource("image_chunk_limit")); }
        let header = encoded.get(position..position + 8).ok_or_else(|| Fault::corrupt("png_container_truncated"))?;
        let length = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        let end = position.checked_add(length).and_then(|value| value.checked_add(12))
            .filter(|value| *value <= encoded.len()).ok_or_else(|| Fault::corrupt("png_container_truncated"))?;
        let kind = &header[4..8];
        if !kind.iter().all(u8::is_ascii_alphabetic) || !kind[2].is_ascii_uppercase() {
            return Err(Fault::corrupt("png_chunk_invalid"));
        }
        if chunks == 1 {
            if kind != b"IHDR" || length != 13 { return Err(Fault::corrupt("png_header_invalid")); }
            let data = &encoded[position + 8..end - 4];
            let width = u32::from_be_bytes(data[..4].try_into().unwrap());
            let height = u32::from_be_bytes(data[4..8].try_into().unwrap());
            check_policy(width, height, max_pixels)?;
            check_png_allocation(data, width, height)?;
            dimensions = Some((width, height));
        } else if kind == b"IHDR" {
            return Err(Fault::corrupt("png_header_invalid"));
        }
        if matches!(kind, b"acTL" | b"fcTL" | b"fdAT") {
            return Err(Fault::unsupported("animated_image_unsupported"));
        }
        if kind == b"IDAT" {
            if ended_idat { return Err(Fault::corrupt("png_idat_order_invalid")); }
            saw_idat = true;
        } else if saw_idat {
            ended_idat = true;
        }
        if kind == b"IEND" {
            if length != 0 || !saw_idat || end != encoded.len() { return Err(Fault::corrupt("png_end_invalid")); }
            return dimensions.ok_or_else(|| Fault::corrupt("png_header_invalid"));
        }
        position = end;
    }
    Err(Fault::corrupt("png_end_missing"))
}

fn check_png_allocation(header: &[u8], width: u32, height: u32) -> Result<(), Fault> {
    let depth = u64::from(header[8]);
    let decoded_channels = match header[9] {
        0 if matches!(depth, 1 | 2 | 4 | 8 | 16) => 1u64,
        2 if matches!(depth, 8 | 16) => 3,
        3 if matches!(depth, 1 | 2 | 4 | 8) => 3,
        4 if matches!(depth, 8 | 16) => 2,
        6 if matches!(depth, 8 | 16) => 4,
        _ => return Err(Fault::corrupt("png_header_invalid")),
    };
    if header[10] != 0 || header[11] != 0 || header[12] > 1 { return Err(Fault::corrupt("png_header_invalid")); }
    let bytes_per_sample = if depth == 16 { 2u64 } else { 1u64 };
    let decoded_bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(decoded_channels))
        .and_then(|samples| samples.checked_mul(bytes_per_sample))
        .ok_or_else(|| Fault::resource("image_decode_allocation_limit"))?;
    if decoded_bytes > MAX_DECODE_ALLOCATION {
        return Err(Fault::resource("image_decode_allocation_limit"));
    }
    Ok(())
}

fn validate_webp(encoded: &[u8]) -> Result<(), Fault> {
    if encoded.len() < 12 || &encoded[..4] != b"RIFF" || &encoded[8..12] != b"WEBP"
        || u64::from(u32::from_le_bytes(encoded[4..8].try_into().unwrap())) + 8 != encoded.len() as u64 {
        return Err(Fault::corrupt("webp_container_invalid"));
    }
    let mut position = 12usize;
    let mut chunks = 0;
    let mut payload = false;
    let mut extended = false;
    while position < encoded.len() {
        chunks += 1;
        if chunks > MAX_CONTAINER_CHUNKS { return Err(Fault::resource("image_chunk_limit")); }
        let header = encoded.get(position..position + 8).ok_or_else(|| Fault::corrupt("webp_container_truncated"))?;
        let length = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        let end = position.checked_add(8).and_then(|value| value.checked_add(length))
            .filter(|value| *value <= encoded.len()).ok_or_else(|| Fault::corrupt("webp_container_truncated"))?;
        let padded_end = end.checked_add(length & 1).filter(|value| *value <= encoded.len())
            .ok_or_else(|| Fault::corrupt("webp_container_truncated"))?;
        if padded_end != end && encoded[end] != 0 { return Err(Fault::corrupt("webp_padding_invalid")); }
        match &header[..4] {
            b"VP8X" => {
                if chunks != 1 || extended || length != 10 { return Err(Fault::corrupt("webp_header_invalid")); }
                let flags = encoded[position + 8];
                if flags & 0x02 != 0 { return Err(Fault::unsupported("animated_image_unsupported")); }
                if flags & 0xc1 != 0 || encoded[position + 9..position + 12] != [0, 0, 0] {
                    return Err(Fault::corrupt("webp_header_invalid"));
                }
                extended = true;
            },
            b"ANIM" | b"ANMF" => return Err(Fault::unsupported("animated_image_unsupported")),
            b"VP8 " | b"VP8L" => {
                if payload { return Err(Fault::corrupt("webp_image_payload_repeated")); }
                payload = true;
            },
            _ => {},
        }
        position = padded_end;
    }
    if !payload { return Err(Fault::corrupt("webp_image_payload_missing")); }
    Ok(())
}

fn decode_gif_cancellable(
    encoded: &[u8], max_pixels: Option<u64>, is_cancelled: &dyn Fn() -> bool,
) -> Result<Option<DynamicImage>, Fault> {
    if is_cancelled() { return Ok(None); }
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::Indexed);
    options.set_memory_limit(gif::MemoryLimit::Bytes(std::num::NonZeroU64::new(MAX_DECODE_ALLOCATION).unwrap()));
    options.check_frame_consistency(true);
    let mut decoder = options.read_info(Cursor::new(encoded)).map_err(gif_fault)?;
    let width = u32::from(decoder.width());
    let height = u32::from(decoder.height());
    check_policy(width, height, max_pixels)?;
    let frame = decoder.next_frame_info().map_err(gif_fault)?
        .ok_or_else(|| Fault::corrupt("gif_frame_missing"))?;
    let (left, top, frame_width, frame_height, interlaced, transparent) =
        (u32::from(frame.left), u32::from(frame.top), u32::from(frame.width), u32::from(frame.height), frame.interlaced, frame.transparent);
    if frame_width == 0 || frame_height == 0 || left + frame_width > width || top + frame_height > height {
        return Err(Fault::corrupt("gif_frame_invalid"));
    }
    let palette = match frame.palette.as_deref() {
        Some(local) => local.to_vec(),
        None => decoder.palette().map_err(gif_fault)?.to_vec(),
    };
    let pixel_bytes = u64::from(width) * u64::from(height) * 4;
    let frame_bytes = u64::from(frame_width) * u64::from(frame_height);
    if pixel_bytes + frame_bytes > MAX_DECODE_ALLOCATION {
        return Err(Fault::resource("image_decode_allocation_limit"));
    }
    if is_cancelled() { return Ok(None); }
    let mut frame_indices = Vec::new();
    frame_indices.try_reserve_exact(frame_bytes as usize).map_err(|_| Fault::resource("image_decode_allocation_limit"))?;
    frame_indices.resize(frame_bytes as usize, 0);
    decoder.read_into_buffer(&mut frame_indices).map_err(gif_fault)?;
    if is_cancelled() { return Ok(None); }
    if decoder.next_frame_info().map_err(gif_fault)?.is_some() {
        return Err(Fault::unsupported("animated_image_unsupported"));
    }
    let mut tail = [0u8; 1];
    if decoder.into_inner().read(&mut tail).map_err(|_| Fault::corrupt("gif_end_invalid"))? != 0 {
        return Err(Fault::corrupt("gif_end_invalid"));
    }
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(pixel_bytes as usize).map_err(|_| Fault::resource("image_decode_allocation_limit"))?;
    pixels.resize(pixel_bytes as usize, 0);
    let passes: &[(u32, u32)] = if interlaced { &[(0, 8), (4, 8), (2, 4), (1, 2)] } else { &[(0, 1)] };
    let mut source_row = 0usize;
    for &(start, step) in passes {
        for y in (start..frame_height).step_by(step as usize) {
            if is_cancelled() { return Ok(None); }
            let row = &frame_indices[source_row * frame_width as usize..(source_row + 1) * frame_width as usize];
            source_row += 1;
            for (x, &index) in row.iter().enumerate() {
                let color = palette.get(usize::from(index) * 3..usize::from(index) * 3 + 3)
                    .ok_or_else(|| Fault::corrupt("gif_palette_index_invalid"))?;
                let destination = (u64::from(top + y) * u64::from(width) + u64::from(left) + x as u64) * 4;
                let destination = usize::try_from(destination).map_err(|_| Fault::resource("image_decode_allocation_limit"))?;
                pixels[destination..destination + 3].copy_from_slice(color);
                pixels[destination + 3] = if transparent == Some(index) { 0 } else { 255 };
            }
        }
    }
    let image = image::RgbaImage::from_raw(width, height, pixels).ok_or_else(|| Fault::resource("image_decode_allocation_limit"))?;
    Ok(Some(DynamicImage::ImageRgba8(image)))
}

fn gif_fault(error: gif::DecodingError) -> Fault {
    match error {
        gif::DecodingError::MemoryLimit | gif::DecodingError::OutOfMemory => Fault::resource("image_decode_allocation_limit"),
        _ => Fault::corrupt("gif_decode_invalid"),
    }
}

#[cfg(test)]
#[path = "image_integrity_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "image_integrity_cancel_tests.rs"]
mod cancellation_tests;
