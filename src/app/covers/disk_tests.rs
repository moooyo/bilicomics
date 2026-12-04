use super::*;
use anyhow::Result;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn name(index: u32) -> String { format!("{index:064x}.png") }

fn stamp(seconds: u64) -> SystemTime { UNIX_EPOCH + Duration::from_secs(seconds) }

fn blob(data: &Path, object: &str, bytes: usize, modified: SystemTime) -> Result<PathBuf> {
    let covers = data.join("covers");
    fs::create_dir_all(&covers)?;
    let path = covers.join(object);
    fs::write(&path, vec![b'c'; bytes])?;
    fs::OpenOptions::new().write(true).open(&path)?.set_modified(modified)?;
    Ok(path)
}

fn managed_files(data: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(data.join("covers"))? {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else { continue; };
        if entry.file_type()?.is_file() && file_name.len() == 68 && file_name.ends_with(".png")
            && file_name.as_bytes()[..64].iter().all(|byte| matches!(*byte, b'0'..=b'9' | b'a'..=b'f')) {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

#[test]
fn publishes_and_decodes_a_real_png_without_exposing_temporary_objects() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let object = name(1);
    let pixel = [17_u8, 83, 149, 255];
    let published = publish_cover(directory.path(), &object, &pixel.repeat(4), 2, 2)?;
    assert_eq!(published, directory.path().join("covers").join(&object));
    let (rgba, width, height) = read_cover(directory.path(), &object)?.expect("The published cover must decode");
    assert!(width > 0 && height > 0);
    assert_eq!(rgba.len(), width as usize * height as usize * 4);
    assert!(rgba.chunks_exact(4).all(|value| value == pixel.as_slice()));
    assert_eq!(fs::read_dir(directory.path().join("covers"))?.count(), 1);
    let result = maintain(directory.path(), MaintenanceRequest::default())?;
    assert!(result.evicted.is_empty());
    assert!(published.is_file());
    Ok(())
}

#[test]
fn sleep_cover_preserves_full_grayscale_geometry_in_the_managed_cache() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let object = name(1);
    let (width, height) = (1536, 2048);
    let luma: Vec<u8> = (0..width * height).map(|index| (index % 16 * 17) as u8).collect();
    let published = publish_sleep_cover(directory.path(), &object, &luma, width, height)?;
    let encoded = read_cover_bytes(directory.path(), &object)?.expect("The sleep cover must be readable");
    assert_eq!(encoded, fs::read(&published)?);
    let decoded = image::load_from_memory_with_format(&encoded, image::ImageFormat::Png)?;
    assert_eq!(decoded.color(), image::ColorType::L8);
    assert_eq!((decoded.width(), decoded.height()), (width, height));
    assert_eq!(decoded.into_luma8().into_raw(), luma);
    assert_eq!(fs::read_dir(directory.path().join("covers"))?.count(), 1);

    // The existing thumbnail consumer keeps its original size contract.
    let (thumbnail, thumbnail_width, thumbnail_height) = read_cover(directory.path(), &object)?
        .expect("A sleep cover can still be consumed as a bounded thumbnail");
    assert!(thumbnail_width <= 480 && thumbnail_height <= 640);
    assert_eq!(thumbnail.len(), (thumbnail_width * thumbnail_height * 4) as usize);
    Ok(())
}

#[test]
fn sleep_cover_rejects_invalid_geometry_and_pixel_lengths_before_creating_files() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for (width, height) in [(0, 1), (1, 0), (1537, 1), (1, 2049), (u32::MAX, u32::MAX)] {
        assert!(publish_sleep_cover(directory.path(), &name(1), &[0], width, height).is_err());
    }
    for pixels in [&[][..], &[0; 3][..], &[0; 5][..]] {
        assert!(publish_sleep_cover(directory.path(), &name(1), pixels, 2, 2).is_err());
    }
    assert!(!directory.path().join("covers").exists());
    assert!(publish_cover(directory.path(), &name(1), &vec![0; 481 * 4], 481, 1).is_err(),
        "The ordinary cover publisher must retain its thumbnail geometry bound");
    assert!(publish_cover(directory.path(), &name(1), &vec![0; 641 * 4], 1, 641).is_err());
    assert!(!directory.path().join("covers").exists());
    Ok(())
}

#[test]
fn sleep_and_thumbnail_covers_share_the_same_byte_and_object_quotas() -> Result<()> {
    for byte_pressure in [false, true] {
        let directory = tempfile::tempdir()?;
        let sleep = publish_sleep_cover(directory.path(), &name(1), &[17; 4], 2, 2)?;
        let thumbnail = publish_cover(directory.path(), &name(2), &[83; 16], 2, 2)?;
        fs::OpenOptions::new().write(true).open(&sleep)?.set_modified(stamp(10))?;
        fs::OpenOptions::new().write(true).open(&thumbnail)?.set_modified(stamp(20))?;
        let byte_limit = if byte_pressure { fs::metadata(&thumbnail)?.len() } else { u64::MAX };
        let file_limit = if byte_pressure { usize::MAX } else { 1 };
        let result = maintain_with_limits(directory.path(), MaintenanceRequest::default(), byte_limit, file_limit)?;
        assert_eq!(result.evicted, vec![name(1)]);
        assert!(!result.needs_more);
        assert!(read_cover_bytes(directory.path(), &name(1))?.is_none());
        assert!(read_cover(directory.path(), &name(2))?.is_some());
        assert_eq!(managed_files(directory.path())?, vec![thumbnail]);
    }
    Ok(())
}

#[test]
fn raw_cover_reads_enforce_the_existing_encoded_byte_limit() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = blob(directory.path(), &name(1), 0, stamp(10))?;
    fs::OpenOptions::new().write(true).open(path)?.set_len(MAX_COVER_BYTES + 1)?;
    assert!(read_cover_bytes(directory.path(), &name(1)).is_err());
    Ok(())
}

#[test]
fn missing_managed_cover_is_a_cache_miss() -> Result<()> {
    let directory = tempfile::tempdir()?;
    fs::create_dir(directory.path().join("covers"))?;
    assert!(read_cover(directory.path(), &name(1))?.is_none());
    assert!(read_cover_bytes(directory.path(), &name(1))?.is_none());
    Ok(())
}

#[test]
fn rejects_traversal_and_noncanonical_names_before_read_or_publish() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let invalid = [
        "cover.png".to_owned(),
        format!("../{}", name(1)),
        format!("{}.png", "A".repeat(64)),
        format!("{}.png", "a".repeat(63)),
        format!("{}.PNG", "a".repeat(64)),
    ];
    for object in invalid {
        assert!(read_cover(directory.path(), &object).is_err(), "Invalid read name was accepted: {object}");
        assert!(read_cover_bytes(directory.path(), &object).is_err(), "Invalid raw read name was accepted: {object}");
        assert!(publish_cover(directory.path(), &object, &[0; 16], 2, 2).is_err(),
            "Invalid publish name was accepted: {object}");
        assert!(publish_sleep_cover(directory.path(), &object, &[0; 4], 2, 2).is_err(),
            "Invalid sleep publish name was accepted: {object}");
    }
    assert!(!directory.path().join(name(1)).exists());
    Ok(())
}

#[test]
fn batch_touch_updates_disk_time_and_changes_the_lru_victim() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let first = blob(directory.path(), &name(1), 16, stamp(10))?;
    let second = blob(directory.path(), &name(2), 16, stamp(20))?;
    let touched = stamp(40);
    let request = MaintenanceRequest {
        touches: BTreeMap::from([(name(1), touched)]),
        protected: BTreeSet::new(),
    };
    let result = maintain_with_limits(directory.path(), request, 16, 10)?;
    assert!(first.is_file(), "The recently used cover must remain on disk");
    assert!(!second.exists(), "The previously newer but now least recently used cover must be evicted");
    assert_eq!(result.evicted, vec![name(2)]);
    assert!(fs::metadata(&first)?.modified()? >= touched, "A touch must update persistent disk recency");
    assert!(!result.needs_more);
    Ok(())
}

#[test]
fn byte_quota_is_independent_of_the_object_count_limit() -> Result<()> {
    let directory = tempfile::tempdir()?;
    blob(directory.path(), &name(1), 10, stamp(10))?;
    blob(directory.path(), &name(2), 11, stamp(20))?;
    blob(directory.path(), &name(3), 12, stamp(30))?;
    let result = maintain_with_limits(directory.path(), MaintenanceRequest::default(), 23, 100)?;
    let remaining = managed_files(directory.path())?;
    let remaining_bytes = remaining.iter().map(|path| fs::metadata(path).map(|metadata| metadata.len()))
        .collect::<std::io::Result<Vec<_>>>()?.into_iter().sum::<u64>();
    assert_eq!(result.evicted, vec![name(1)]);
    assert_eq!(remaining_bytes, 23);
    assert_eq!(remaining.len(), 2);
    assert!(!result.needs_more);
    Ok(())
}

#[test]
fn protected_cover_is_not_an_eviction_candidate() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let protected = blob(directory.path(), &name(1), 16, stamp(10))?;
    let candidate = blob(directory.path(), &name(2), 16, stamp(20))?;
    let request = MaintenanceRequest {
        touches: BTreeMap::new(),
        protected: BTreeSet::from([name(1)]),
    };
    let result = maintain_with_limits(directory.path(), request, 16, 1)?;
    assert!(protected.is_file());
    assert!(!candidate.exists());
    assert_eq!(result.evicted, vec![name(2)]);
    Ok(())
}

#[test]
fn count_pressure_converges_through_bounded_eviction_batches() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for index in 0..300 { blob(directory.path(), &name(index), 1, stamp(10 + index as u64))?; }
    let mut removed = 0;
    let mut finished = false;
    for batch in 0..16 {
        let result = maintain_with_limits(directory.path(), MaintenanceRequest::default(), u64::MAX, 5)?;
        assert!(result.evicted.len() <= 128, "One maintenance batch must remain bounded");
        removed += result.evicted.len();
        if batch == 0 { assert!(result.needs_more, "The first bounded batch cannot remove all excess objects"); }
        if !result.needs_more { finished = true; break; }
    }
    assert!(finished, "Repeated bounded maintenance must converge");
    assert_eq!(managed_files(directory.path())?.len(), 5);
    assert_eq!(removed, 295);
    Ok(())
}

#[test]
fn maintenance_does_not_visit_demo_pages_retained_pins_or_unknown_objects() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let managed = blob(directory.path(), &name(1), 8, stamp(10))?;
    let sentinels = [
        directory.path().join("demo/fixtures/covers").join(name(2)),
        directory.path().join("accounts/account/pages").join(name(3)),
        directory.path().join("retained").join(name(4)),
        directory.path().join("pins").join(name(5)),
        directory.path().join("covers/demo").join(name(6)),
        directory.path().join("covers/unknown.png"),
        directory.path().join("covers/notes.pending"),
    ];
    for path in &sentinels {
        fs::create_dir_all(path.parent().expect("Every sentinel has a parent"))?;
        fs::write(path, b"preserved sentinel")?;
    }
    let named_directory = directory.path().join("covers").join(name(7));
    fs::create_dir(&named_directory)?;
    fs::write(named_directory.join("sentinel"), b"preserved directory")?;
    let result = maintain_with_limits(directory.path(), MaintenanceRequest::default(), 0, 0)?;
    assert_eq!(result.evicted, vec![name(1)]);
    assert!(!managed.exists());
    for path in &sentinels { assert_eq!(fs::read(path)?, b"preserved sentinel"); }
    assert_eq!(fs::read(named_directory.join("sentinel"))?, b"preserved directory");
    Ok(())
}

#[cfg(unix)]
#[test]
fn cover_directory_symlink_is_rejected_without_changing_its_target() -> Result<()> {
    use std::os::unix::fs::symlink;
    let directory = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let target = outside.path().join(name(1));
    image::save_buffer(&target, &[0; 16], 2, 2, image::ColorType::Rgba8)?;
    let original = fs::read(&target)?;
    symlink(outside.path(), directory.path().join("covers"))?;
    assert!(read_cover(directory.path(), &name(1)).is_err());
    assert!(read_cover_bytes(directory.path(), &name(1)).is_err());
    assert!(publish_cover(directory.path(), &name(1), &[255; 16], 2, 2).is_err());
    assert!(publish_sleep_cover(directory.path(), &name(1), &[255; 4], 2, 2).is_err());
    assert!(maintain_with_limits(directory.path(), MaintenanceRequest::default(), 0, 0).is_err());
    assert_eq!(fs::read(&target)?, original);
    Ok(())
}

#[cfg(unix)]
#[test]
fn managed_leaf_symlink_is_not_read_replaced_or_followed_by_gc() -> Result<()> {
    use std::os::unix::fs::symlink;
    let directory = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let target = outside.path().join("external.png");
    image::save_buffer(&target, &[0; 16], 2, 2, image::ColorType::Rgba8)?;
    let original = fs::read(&target)?;
    let removable = blob(directory.path(), &name(1), 8, stamp(10))?;
    let link = directory.path().join("covers").join(name(2));
    symlink(&target, &link)?;
    assert!(read_cover(directory.path(), &name(2)).is_err());
    assert!(read_cover_bytes(directory.path(), &name(2)).is_err());
    assert!(publish_cover(directory.path(), &name(2), &[255; 16], 2, 2).is_err());
    assert!(publish_sleep_cover(directory.path(), &name(2), &[255; 4], 2, 2).is_err());
    let result = maintain_with_limits(directory.path(), MaintenanceRequest::default(), 0, 0)?;
    assert_eq!(result.evicted, vec![name(1)]);
    assert!(!removable.exists());
    assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
    assert_eq!(fs::read(&target)?, original);
    Ok(())
}

#[test]
fn temporary_cleanup_removes_other_process_pending_files_and_keeps_current_process() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let covers = directory.path().join("covers");
    fs::create_dir(&covers)?;
    let other_pid = std::process::id().wrapping_add(1).max(1);
    let stale = covers.join(format!(".cover-{other_pid}-{}.pending", "a".repeat(32)));
    let mine = covers.join(format!(".cover-{}-{}.pending", std::process::id(), "b".repeat(32)));
    fs::write(&stale, b"stale cover")?;
    fs::write(&mine, b"in-flight cover")?;
    maintain_with_limits(directory.path(), MaintenanceRequest::default(), 0, 0)?;
    assert!(!stale.exists());
    assert!(mine.exists());
    Ok(())
}

#[test]
fn malformed_temporary_names_are_preserved() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let covers = directory.path().join("covers");
    fs::create_dir(&covers)?;
    let names = [
        format!(".cover-0-{}.pending", "a".repeat(32)),
        format!(".cover-00042-{}.pending", "a".repeat(32)),
        format!(".cover--42-{}.pending", "a".repeat(32)),
        format!(".cover-42-{}.pending", "A".repeat(32)),
        format!(".cover-42-{}.pending", "a".repeat(31)),
        format!(".cover-42949672960-{}.pending", "a".repeat(32)),
        "notes.pending".to_owned(),
    ];
    for object in &names { fs::write(covers.join(object), b"unknown ownership")?; }
    maintain_with_limits(directory.path(), MaintenanceRequest::default(), 0, 0)?;
    for object in names { assert_eq!(fs::read(covers.join(object))?, b"unknown ownership"); }
    Ok(())
}
