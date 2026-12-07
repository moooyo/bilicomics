#[cfg(test)]
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use image::ImageEncoder;
use kindle_hw::disk_cache::{
    DEFAULT_DISK_BUDGET_BYTES, DEFAULT_DISK_FILE_LIMIT, DEFAULT_MAX_OBJECT_BYTES, DiskCache,
    DiskCacheConfig,
};
pub(super) use kindle_hw::disk_cache::{MaintenanceRequest, MaintenanceResult};

pub(super) const COVER_DISK_BUDGET: u64 = DEFAULT_DISK_BUDGET_BYTES;
pub(super) const COVER_DISK_FILE_LIMIT: usize = DEFAULT_DISK_FILE_LIMIT;
const MAX_COVER_BYTES: u64 = DEFAULT_MAX_OBJECT_BYTES;

fn cover_cache(data_dir: &Path, budget_bytes: u64, file_limit: usize) -> DiskCache {
    DiskCache::new(
        data_dir.join("covers"),
        DiskCacheConfig {
            extension: ".png".to_owned(),
            temp_prefix: ".cover-".to_owned(),
            budget_bytes,
            file_limit,
            max_object_bytes: MAX_COVER_BYTES,
        },
    )
}

#[cfg(test)]
pub(super) fn read_cover(data_dir: &Path, name: &str) -> Result<Option<(Vec<u8>, u32, u32)>> {
    read_cover_bytes(data_dir, name)?
        .map(super::super::startup::decode_cover_bytes)
        .transpose()
}

pub(super) fn read_cover_rgb(
    data_dir: &Path,
    name: &str,
) -> Result<Option<slint::SharedPixelBuffer<slint::Rgb8Pixel>>> {
    read_cover_bytes(data_dir, name)?
        .map(super::super::startup::decode_cover_bytes_rgb)
        .transpose()
}

/// Read a managed object without imposing the thumbnail decoder's geometry.
pub(super) fn read_cover_bytes(data_dir: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    cover_cache(data_dir, COVER_DISK_BUDGET, COVER_DISK_FILE_LIMIT)
        .read_bytes(name)
        .context("Read a cached cover")
}

pub(super) fn publish_cover(
    data_dir: &Path,
    name: &str,
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Result<PathBuf> {
    let cache = cover_cache(data_dir, COVER_DISK_BUDGET, COVER_DISK_FILE_LIMIT);
    ensure!(cache.is_managed_name(name), "Invalid cached cover name");
    ensure!(
        width > 0 && height > 0 && width <= 480 && height <= 640,
        "Invalid prepared cover dimensions"
    );
    ensure!(
        (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            == Some(rgba.len()),
        "Invalid prepared cover pixel count"
    );
    publish_png(&cache, name, rgba, width, height, image::ExtendedColorType::Rgba8)
}

/// Share the bounded managed cache while retaining a screen-sized L8 image.
pub(super) fn publish_sleep_cover(
    data_dir: &Path,
    name: &str,
    luma: &[u8],
    width: u32,
    height: u32,
) -> Result<PathBuf> {
    let cache = cover_cache(data_dir, COVER_DISK_BUDGET, COVER_DISK_FILE_LIMIT);
    ensure!(cache.is_managed_name(name), "Invalid cached cover name");
    ensure!(
        width > 0 && height > 0 && width <= 1536 && height <= 2048,
        "Invalid prepared sleep cover dimensions"
    );
    ensure!(
        (width as usize).checked_mul(height as usize) == Some(luma.len()),
        "Invalid prepared sleep cover pixel count"
    );
    publish_png(&cache, name, luma, width, height, image::ExtendedColorType::L8)
}

fn publish_png(
    cache: &DiskCache,
    name: &str,
    pixels: &[u8],
    width: u32,
    height: u32,
    color: image::ExtendedColorType,
) -> Result<PathBuf> {
    let mut encoded = Vec::new();
    image::codecs::png::PngEncoder::new(&mut encoded)
        .write_image(pixels, width, height, color)
        .context("Encode a prepared cover")?;
    ensure!(
        encoded.len() as u64 <= MAX_COVER_BYTES,
        "Prepared cover exceeds its byte limit"
    );
    cache.write_bytes(name, &encoded).context("Publish a cached cover")
}

pub(super) fn maintain(data_dir: &Path, request: MaintenanceRequest) -> Result<MaintenanceResult> {
    maintain_with_limits(
        data_dir,
        request,
        COVER_DISK_BUDGET,
        COVER_DISK_FILE_LIMIT,
    )
}

fn maintain_with_limits(
    data_dir: &Path,
    request: MaintenanceRequest,
    maximum_bytes: u64,
    maximum_files: usize,
) -> Result<MaintenanceResult> {
    cover_cache(data_dir, maximum_bytes, maximum_files)
        .maintain(&request)
        .context("Maintain the cover cache directory")
}

#[cfg(test)]
#[path = "disk_tests.rs"]
mod tests;
