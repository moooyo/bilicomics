use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use image::ImageEncoder;

pub(super) const COVER_DISK_BUDGET: u64 = 128 * 1024 * 1024;
pub(super) const COVER_DISK_FILE_LIMIT: usize = 1024;
const MAX_COVER_BYTES: u64 = 8 * 1024 * 1024;
const CANDIDATE_LIMIT: usize = 256;
const EVICTION_BATCH: usize = 128;
const TEMPORARY_BATCH: usize = 128;
static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub(super) struct MaintenanceRequest {
    pub touches: BTreeMap<String, SystemTime>,
    pub protected: BTreeSet<String>,
}

pub(super) struct MaintenanceResult {
    pub evicted: Vec<String>,
    pub needs_more: bool,
}

struct Candidate {
    name: String,
    bytes: u64,
    modified: SystemTime,
}

fn managed_name(name: &str) -> bool {
    name.len() == 68
        && name.ends_with(".png")
        && name.as_bytes()[..64]
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

fn temporary_owner(name: &str) -> Option<u32> {
    let body = name.strip_prefix(".cover-")?.strip_suffix(".pending")?;
    let (owner, nonce) = body.split_once('-')?;
    if owner.is_empty()
        || owner.starts_with('0')
        || owner.len() > 10
        || !owner.bytes().all(|byte| byte.is_ascii_digit())
        || nonce.len() != 32
        || !nonce
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let owner = owner.parse::<u32>().ok()?;
    (owner > 0).then_some(owner)
}

fn covers_dir(data_dir: &Path, create: bool) -> Result<Option<PathBuf>> {
    ensure!(
        data_dir
            .components()
            .all(|part| !matches!(part, Component::ParentDir)),
        "Cover data directory traversal is not allowed"
    );
    let path = data_dir.join("covers");
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "Cover cache directory must be a real directory"
            );
            Ok(Some(path))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            fs::create_dir_all(&path).context("Create the cover cache directory")?;
            let metadata = fs::symlink_metadata(&path)?;
            ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "Cover cache directory must be a real directory"
            );
            Ok(Some(path))
        }
        Err(error) => Err(error).context("Inspect the cover cache directory"),
    }
}

fn open_regular(path: &Path, writable: bool) -> Result<Option<File>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Inspect a cached cover object"),
    };
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "A cached cover must be a regular file"
    );
    let mut options = OpenOptions::new();
    options.read(true).write(writable);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    match options.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("Open a cached cover object"),
    }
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
    ensure!(managed_name(name), "Invalid cached cover name");
    let Some(directory) = covers_dir(data_dir, false)? else {
        return Ok(None);
    };
    let Some(file) = open_regular(&directory.join(name), false)? else {
        return Ok(None);
    };
    ensure!(
        file.metadata()?.len() <= MAX_COVER_BYTES,
        "Cached cover exceeds its byte limit"
    );
    let mut encoded = Vec::new();
    file.take(MAX_COVER_BYTES + 1)
        .read_to_end(&mut encoded)
        .context("Read a cached cover")?;
    ensure!(
        encoded.len() as u64 <= MAX_COVER_BYTES,
        "Cached cover exceeds its byte limit"
    );
    Ok(Some(encoded))
}

pub(super) fn publish_cover(
    data_dir: &Path,
    name: &str,
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Result<PathBuf> {
    ensure!(managed_name(name), "Invalid cached cover name");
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
    publish_png(data_dir, name, rgba, width, height, image::ExtendedColorType::Rgba8)
}

/// Share the bounded managed cache while retaining a screen-sized L8 image.
pub(super) fn publish_sleep_cover(
    data_dir: &Path,
    name: &str,
    luma: &[u8],
    width: u32,
    height: u32,
) -> Result<PathBuf> {
    ensure!(managed_name(name), "Invalid cached cover name");
    ensure!(
        width > 0 && height > 0 && width <= 1536 && height <= 2048,
        "Invalid prepared sleep cover dimensions"
    );
    ensure!(
        (width as usize).checked_mul(height as usize) == Some(luma.len()),
        "Invalid prepared sleep cover pixel count"
    );
    publish_png(data_dir, name, luma, width, height, image::ExtendedColorType::L8)
}

fn publish_png(
    data_dir: &Path,
    name: &str,
    pixels: &[u8],
    width: u32,
    height: u32,
    color: image::ExtendedColorType,
) -> Result<PathBuf> {
    let directory = covers_dir(data_dir, true)?.context("Create the cached cover directory")?;
    let target = directory.join(name);
    if let Ok(metadata) = fs::symlink_metadata(&target) {
        ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "A cached cover target must be a regular file"
        );
    }
    let mut temporary = TemporaryFile::create(&directory)?;
    image::codecs::png::PngEncoder::new(temporary.file_mut())
        .write_image(pixels, width, height, color)
        .context("Encode a prepared cover")?;
    ensure!(
        temporary.file_mut().metadata()?.len() <= MAX_COVER_BYTES,
        "Prepared cover exceeds its byte limit"
    );
    temporary.publish(&target)?;
    Ok(target)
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
    let Some(directory) = covers_dir(data_dir, false)? else {
        return Ok(MaintenanceResult {
            evicted: Vec::new(),
            needs_more: false,
        });
    };
    for (name, touched) in request.touches {
        if !managed_name(&name) {
            continue;
        }
        if let Ok(Some(file)) = open_regular(&directory.join(&name), true) {
            if file
                .metadata()?
                .modified()
                .map_or(true, |modified| touched > modified)
            {
                file.set_modified(touched)
                    .context("Update a cached cover access time")?;
            }
        }
    }
    let current_pid = std::process::id();
    let mut total_bytes = 0_u64;
    let mut total_files = 0_usize;
    let mut candidates = Vec::<Candidate>::with_capacity(CANDIDATE_LIMIT);
    let mut temporaries = Vec::with_capacity(TEMPORARY_BATCH);
    let mut temporary_more = false;
    for entry in fs::read_dir(&directory).context("Read the cover cache directory")? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let path = entry.path();
        if let Some(owner) = temporary_owner(&name) {
            if owner == current_pid {
                continue;
            }
            if temporaries.len() >= TEMPORARY_BATCH {
                temporary_more = true;
                continue;
            }
            if fs::symlink_metadata(&path)
                .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
            {
                temporaries.push(path);
            }
            continue;
        }
        if !managed_name(&name) {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            continue;
        }
        total_bytes = total_bytes.saturating_add(metadata.len());
        total_files = total_files.saturating_add(1);
        if request.protected.contains(&name) {
            continue;
        }
        let candidate = Candidate {
            name,
            bytes: metadata.len(),
            modified: metadata.modified().unwrap_or(UNIX_EPOCH),
        };
        if candidates.len() < CANDIDATE_LIMIT {
            candidates.push(candidate);
        } else {
            let newest = candidates
                .iter()
                .enumerate()
                .max_by(|(_, left), (_, right)| {
                    left.modified
                        .cmp(&right.modified)
                        .then_with(|| left.name.cmp(&right.name))
                })
                .map(|(index, _)| index)
                .unwrap();
            let previous = &candidates[newest];
            if candidate
                .modified
                .cmp(&previous.modified)
                .then_with(|| candidate.name.cmp(&previous.name))
                .is_lt()
            {
                candidates[newest] = candidate;
            }
        }
    }
    for path in temporaries {
        let _ = fs::remove_file(path);
    }
    candidates.sort_by(|left, right| {
        left.modified
            .cmp(&right.modified)
            .then_with(|| left.name.cmp(&right.name))
    });
    let mut evicted = Vec::new();
    for candidate in candidates {
        if (total_bytes <= maximum_bytes && total_files <= maximum_files)
            || evicted.len() >= EVICTION_BATCH
        {
            break;
        }
        let path = directory.join(&candidate.name);
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_file()
            || metadata.file_type().is_symlink()
            || metadata.len() != candidate.bytes
            || metadata.modified().unwrap_or(UNIX_EPOCH) != candidate.modified
        {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                total_bytes = total_bytes.saturating_sub(candidate.bytes);
                total_files = total_files.saturating_sub(1);
                evicted.push(candidate.name);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Remove a cached cover object"),
        }
    }
    Ok(MaintenanceResult {
        evicted,
        needs_more: temporary_more || total_bytes > maximum_bytes || total_files > maximum_files,
    })
}

struct TemporaryFile {
    path: PathBuf,
    file: Option<File>,
    published: bool,
}

impl TemporaryFile {
    fn create(directory: &Path) -> Result<Self> {
        for _ in 0..16 {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
            let sequence = NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed);
            let name = format!(
                ".cover-{}-{stamp:016x}{sequence:016x}.pending",
                std::process::id()
            );
            let path = directory.join(name);
            let mut options = OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                        published: false,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error).context("Create a private cover temporary file"),
            }
        }
        anyhow::bail!("Could not allocate a private cover temporary file")
    }

    fn file_mut(&mut self) -> &mut File {
        self.file.as_mut().expect("The cover temporary file is open")
    }

    fn publish(mut self, target: &Path) -> Result<()> {
        self.file_mut()
            .sync_all()
            .context("Sync a prepared cover")?;
        drop(self.file.take());
        fs::rename(&self.path, target).context("Publish a cached cover")?;
        self.published = true;
        Ok(())
    }
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.published {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
#[path = "disk_tests.rs"]
mod tests;
