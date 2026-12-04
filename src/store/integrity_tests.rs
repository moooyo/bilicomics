use super::*;
use crate::domain::PageDescriptor;
use crate::image_integrity::validate_image;
use sha2::{Digest, Sha256};
use std::io::Cursor;

const ACCOUNT: &str = "store-integrity-fixture";

fn manifest(count: usize) -> ImageIndex {
    ImageIndex {
        episode_id: "episode".to_owned(),
        revision: "revision".to_owned(),
        images: (0..count).map(|index| PageDescriptor {
            id: format!("page-{index}"), index, width: 8, height: 12,
        }).collect(),
        ..Default::default()
    }
}

fn running_task(count: usize) -> DownloadRecord {
    DownloadRecord {
        id: "task".to_owned(), comic_id: "comic".to_owned(),
        episode_id: "episode".to_owned(), revision: "revision".to_owned(),
        status: DownloadStatus::Running, total_pages: count as u32, generation: 1,
        ..Default::default()
    }
}

fn encoded_page(shade: u8) -> Result<Vec<u8>> {
    let image = image::DynamicImage::ImageLuma8(image::ImageBuffer::from_pixel(8, 12, image::Luma([shade])));
    let mut encoded = Cursor::new(Vec::new());
    image.write_to(&mut encoded, image::ImageFormat::Png)?;
    Ok(encoded.into_inner())
}

fn receipt_for(encoded: &[u8], page_index: usize) -> PageReceipt {
    let sha256 = format!("{:x}", Sha256::digest(encoded));
    PageReceipt {
        episode_id: "episode".to_owned(), revision: "revision".to_owned(),
        page_id: format!("page-{page_index}"), page_index,
        file_name: format!("{sha256}.png"), sha256, bytes: encoded.len() as u64,
        width: 8, height: 12, verified_at: 20,
        ..Default::default()
    }
}

fn verified_receipt_for(encoded: &[u8], page_index: usize) -> Result<(PageReceipt, DecodedImageProof)> {
    let proof = validate_image(encoded, None)?;
    Ok((receipt_for(encoded, page_index), proof))
}

fn publish_verified(store: &mut Store, receipt: &PageReceipt, proof: &DecodedImageProof) -> Result<()> {
    let generation = store.load_download(ACCOUNT, "task")?.context("The fixture task is missing")?.generation;
    store.begin_verified_page_commit_generation(ACCOUNT, "task", generation, receipt, proof)?;
    store.commit_verified_page_generation(ACCOUNT, "task", generation, receipt, proof)
}

#[test]
fn completion_requires_explicit_confirmation_of_every_retained_page() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut store = Store::open(directory.path().join("metadata.sqlite3"))?;
    store.save_index(ACCOUNT, &manifest(2))?;
    store.save_download(ACCOUNT, &DownloadRecord { retained: true, ..running_task(2) })?;
    let (first, first_proof) = verified_receipt_for(&encoded_page(31)?, 0)?;
    let first = PageReceipt { retained: true, ..first };
    let (final_page, final_proof) = verified_receipt_for(&encoded_page(67)?, 1)?;
    publish_verified(&mut store, &first, &first_proof)?;
    publish_verified(&mut store, &final_page, &final_proof)?;
    let mut completed = store.load_download(ACCOUNT, "task")?.unwrap();
    assert_eq!(completed.status, DownloadStatus::Running);
    assert_eq!((completed.completed_pages, completed.total_pages), (2, 2));
    completed.status = DownloadStatus::Completed;
    assert!(store.save_download(ACCOUNT, &completed).is_err());
    assert_eq!(store.load_download(ACCOUNT, "task")?.unwrap().status, DownloadStatus::Running);
    store.retain_page(ACCOUNT, "episode", "revision", "page-1")?;
    store.save_download(ACCOUNT, &completed)?;
    assert_eq!(store.load_download(ACCOUNT, "task")?.unwrap().status, DownloadStatus::Completed);
    Ok(())
}

#[test]
fn the_same_revision_cannot_shrink_or_change_any_page_descriptor() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(directory.path().join("metadata.sqlite3"))?;
    let original = manifest(45);
    store.save_index(ACCOUNT, &original)?;

    let mut shortened = original.clone();
    shortened.images.truncate(40);
    assert!(store.save_index(ACCOUNT, &shortened).is_err());
    let mut renamed = original.clone();
    renamed.images[44].id = "different-final-page".to_owned();
    assert!(store.save_index(ACCOUNT, &renamed).is_err());
    let mut resized = original.clone();
    resized.images[44].height += 1;
    assert!(store.save_index(ACCOUNT, &resized).is_err());
    let mut reordered = original.clone();
    reordered.images.swap(0, 1);
    reordered.images[0].index = 0;
    reordered.images[1].index = 1;
    assert!(store.save_index(ACCOUNT, &reordered).is_err());
    assert_eq!(store.load_index(ACCOUNT, "episode", Some("revision"))?.unwrap().images, original.images);

    let mut hydrated = original.clone();
    hydrated.paths = vec!["https://temporary.invalid/new-authorization".to_owned(); 45];
    hydrated.extra = serde_json::json!({"fixture_transport_token": "transient"});
    store.save_index(ACCOUNT, &hydrated)?;
    let stored = store.load_index(ACCOUNT, "episode", Some("revision"))?.unwrap();
    assert_eq!(stored.images, original.images);
    assert!(stored.paths.is_empty());
    assert!(stored.extra.is_null());
    store.save_index("another-account", &shortened)?;
    shortened.revision = "new-revision".to_owned();
    store.save_index(ACCOUNT, &shortened)?;
    Ok(())
}

#[test]
fn a_pending_source_refresh_is_durable_and_cannot_complete_from_its_old_cache() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("metadata.sqlite3");
    let mut store = Store::open(&database)?;
    store.save_index(ACCOUNT, &manifest(1))?;
    store.save_download(ACCOUNT, &DownloadRecord { retained: true, ..running_task(1) })?;
    let (page, proof) = verified_receipt_for(&encoded_page(181)?, 0)?;
    let page = PageReceipt { retained: true, ..page };
    publish_verified(&mut store, &page, &proof)?;
    store.begin_verified_page_commit_generation(ACCOUNT, "task", 1, &page, &proof)?;
    let completed = DownloadRecord {
        status: DownloadStatus::Completed,
        ..store.load_download(ACCOUNT, "task")?.unwrap()
    };
    store.save_download(ACCOUNT, &completed)?;
    let mut legacy_json = serde_json::to_value(&completed)?;
    legacy_json.as_object_mut().unwrap().remove("refresh_source");
    assert!(!serde_json::from_value::<DownloadRecord>(legacy_json)?.refresh_source);

    let mut refresh = DownloadRecord { status: DownloadStatus::Queued, refresh_source: true, ..completed };
    assert!(store.save_download(ACCOUNT, &refresh).is_err());
    refresh.generation += 1;
    store.save_download(ACCOUNT, &refresh)?;
    assert!(store.pending_page_commits(ACCOUNT)?.is_empty());
    drop(store);
    let mut reopened = Store::open(&database)?;
    let pending = reopened.load_download(ACCOUNT, "task")?.unwrap();
    assert!(pending.refresh_source);
    assert_eq!(pending.status, DownloadStatus::Queued);
    assert!(reopened.save_download(ACCOUNT, &DownloadRecord {
        status: DownloadStatus::Completed, ..pending.clone()
    }).is_err());
    assert!(reopened.save_download(ACCOUNT, &DownloadRecord {
        status: DownloadStatus::Completed, refresh_source: false, ..pending.clone()
    }).is_err());
    assert!(reopened.save_download(ACCOUNT, &DownloadRecord {
        status: DownloadStatus::Paused, refresh_source: false, ..pending.clone()
    }).is_err());
    let running = DownloadRecord { status: DownloadStatus::Running, ..pending };
    reopened.save_download(ACCOUNT, &running)?;
    assert!(reopened.begin_verified_page_commit_generation(ACCOUNT, "task", running.generation, &page, &proof).is_err());
    assert!(reopened.commit_verified_page_generation(ACCOUNT, "task", running.generation, &page, &proof).is_err());
    reopened.save_download(ACCOUNT, &DownloadRecord { status: DownloadStatus::Failed, ..running })?;
    assert!(Store::open(&database)?.load_download(ACCOUNT, "task")?.unwrap().refresh_source);
    assert_eq!(reopened.page_receipt(ACCOUNT, "episode", "revision", "page-0")?, Some(page));
    Ok(())
}

#[test]
fn only_a_checked_refresh_can_bind_a_new_revision_and_old_revision_content_remains_intact() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut store = Store::open(directory.path().join("metadata.sqlite3"))?;
    let old_index = manifest(1);
    store.save_index(ACCOUNT, &old_index)?;
    store.save_download(ACCOUNT, &DownloadRecord { retained: true, ..running_task(1) })?;
    let (page, proof) = verified_receipt_for(&encoded_page(191)?, 0)?;
    let page = PageReceipt { retained: true, ..page };
    publish_verified(&mut store, &page, &proof)?;
    let original = store.load_download(ACCOUNT, "task")?.unwrap();
    let mut target = manifest(2);
    target.revision = "expanded-revision".to_owned();
    let mut checked = DownloadRecord {
        revision: target.revision.clone(), generation: original.generation + 1,
        total_pages: 2, completed_pages: 0, bytes: 0,
        ..original.clone()
    };
    assert!(store.save_download(ACCOUNT, &checked).is_err());
    let refresh = DownloadRecord {
        status: DownloadStatus::Queued, refresh_source: true, generation: checked.generation,
        ..original
    };
    store.save_download(ACCOUNT, &refresh)?;
    assert!(store.save_download(ACCOUNT, &checked).is_err());
    store.save_index(ACCOUNT, &target)?;
    assert!(store.save_download(ACCOUNT, &DownloadRecord {
        total_pages: refresh.total_pages, completed_pages: refresh.completed_pages, bytes: refresh.bytes,
        ..checked.clone()
    }).is_err());
    assert!(store.save_download(ACCOUNT, &DownloadRecord {
        generation: checked.generation + 1, ..checked.clone()
    }).is_err());
    checked.status = DownloadStatus::Running;
    store.save_download(ACCOUNT, &checked)?;
    let rebound = store.load_download(ACCOUNT, "task")?.unwrap();
    assert_eq!(rebound.revision, target.revision);
    assert!(!rebound.refresh_source);
    assert_eq!((rebound.total_pages, rebound.completed_pages, rebound.bytes), (2, 0, 0));
    assert_eq!(store.load_index(ACCOUNT, "episode", Some("revision"))?.unwrap().images, old_index.images);
    assert_eq!(store.page_receipt(ACCOUNT, "episode", "revision", "page-0")?, Some(page));
    assert!(store.page_receipts(ACCOUNT, "episode", &target.revision)?.is_empty());
    assert_eq!(store.load_index(ACCOUNT, "episode", Some(&target.revision))?.unwrap().images, target.images);
    Ok(())
}
