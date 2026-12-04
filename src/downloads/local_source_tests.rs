use super::*;
use crate::{
    domain::{ImageIndex, PageDescriptor},
    downloads::DownloadManager,
    image_integrity::{identity_computation_count, validate_image},
    reader::{ReaderPreparationProfile, ReaderResources, ValidatedGraySource},
    source::BiliClient,
    store::{DownloadRecord, DownloadStatus},
};
use image::{DynamicImage, GrayImage, ImageFormat, Luma};
use std::{io::Cursor, sync::Arc};

const ACCOUNT: &str = "local-source-fixture";
const EPISODE: &str = "episode-local-source";
const REVISION: &str = "revision-local-source";
const PAGE_ID: &str = "page-local-source";

struct Fixture {
    _directory: tempfile::TempDir,
    resolver: LocalPageResolver,
    database: PathBuf,
    path: PathBuf,
    receipt: PageReceipt,
}

impl Fixture {
    fn new() -> Self { Self::with_encoded(encoded_image(31)) }

    fn with_encoded(encoded: Vec<u8>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let client = Arc::new(BiliClient::offline(directory.path()).unwrap());
        let manager = DownloadManager::new(directory.path(), ACCOUNT.to_owned(), 1,
            client, runtime.handle().clone()).unwrap();
        let sha256 = crate::image_integrity::sha256_hex(&encoded);
        let receipt = PageReceipt {
            episode_id: EPISODE.to_owned(), revision: REVISION.to_owned(), page_id: PAGE_ID.to_owned(),
            page_index: 0, file_name: format!("{sha256}.png"), sha256, bytes: encoded.len() as u64,
            width: 9, height: 13, retained: false, verified_at: 1,
        };
        let index = ImageIndex {
            episode_id: EPISODE.to_owned(), revision: REVISION.to_owned(),
            images: vec![PageDescriptor { id: PAGE_ID.to_owned(), index: 0, width: 9, height: 13 }],
            ..Default::default()
        };
        let task = DownloadRecord {
            id: "task-local-source".to_owned(), comic_id: "comic-local-source".to_owned(),
            episode_id: EPISODE.to_owned(), revision: REVISION.to_owned(),
            status: DownloadStatus::Running, total_pages: 1, generation: 1, ..Default::default()
        };
        let mut store = Store::open(manager.database_path()).unwrap();
        store.save_index(ACCOUNT, &index).unwrap();
        store.save_download(ACCOUNT, &task).unwrap();
        store.begin_page_commit_generation(ACCOUNT, &task.id, task.generation, &receipt).unwrap();
        let path = manager.pages_root().join(&receipt.file_name);
        fs::write(&path, &encoded).unwrap();
        store.commit_page_generation(ACCOUNT, &task.id, task.generation, &receipt).unwrap();
        Self {
            _directory: directory,
            resolver: manager.page_resolver(),
            database: manager.database_path().to_path_buf(),
            path,
            receipt,
        }
    }

    fn read(&self, cancellation: &AtomicBool, profile: Option<&mut ReaderPreparationProfile>) -> Result<Option<ValidatedGraySource>> {
        if let Some(profile) = profile {
            Ok(self.resolver.with_local_page_or_unchanged_profiled(
                EPISODE, REVISION, PAGE_ID, None, cancellation, profile,
                |profile| &mut profile.stages,
                |receipt, profile| crate::reader::lookup_cached_receipt_source(receipt, Some(profile)),
                |receipt, encoded, profile| crate::reader::decode_receipt_source_profiled(
                    receipt, encoded, cancellation, Some(profile)),
            )?.flatten())
        } else {
            Ok(self.resolver.with_local_page_or_unchanged(
                EPISODE, REVISION, PAGE_ID, None, cancellation,
                |receipt| crate::reader::lookup_cached_receipt_source(receipt, None),
                |receipt, encoded| crate::reader::decode_receipt_source_profiled(
                    receipt, encoded, cancellation, None),
            )?.flatten())
        }
    }

    fn current(&self) -> Option<PageReceipt> {
        Store::open(&self.database).unwrap().page_receipt(ACCOUNT, EPISODE, REVISION, PAGE_ID).unwrap()
    }
}

fn encoded_image(tone: u8) -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::ImageLuma8(GrayImage::from_pixel(9, 13, Luma([tone])))
        .write_to(&mut bytes, ImageFormat::Png).unwrap();
    bytes.into_inner()
}

fn assert_stage(profile: &ReaderPreparationProfile, name: &'static str, completed: u32, partial: u32) {
    let totals = profile.stages.get(name).unwrap_or_else(|| panic!("Missing stage {name}: {:?}", profile.stages));
    assert_eq!((totals.attempts, totals.completed, totals.partial), (completed + partial, completed, partial),
        "Unexpected totals for {name}: {totals:?}");
}

#[test]
fn cold_read_and_cache_hit_and_prepared_hit_never_recompute_sha256() {
    let fixture = Fixture::new();
    ReaderResources::shared().remove_digest(&fixture.receipt.sha256);
    let cancelled = AtomicBool::new(false);

    // Cold read: reads once, decodes once, zero SHA-256.
    let hashes = identity_computation_count();
    let mut cold = ReaderPreparationProfile::default();
    let source = fixture.read(&cancelled, Some(&mut cold)).unwrap().unwrap();
    assert_eq!(source.proof().sha256(), fixture.receipt.sha256);
    assert_eq!(identity_computation_count(), hashes);
    assert_stage(&cold, "receipt_lookup", 1, 0);
    assert_stage(&cold, "source_read", 1, 0);
    assert!(!cold.stages.contains_key("source_hash"));
    assert_stage(&cold, "decode", 1, 0);
    assert_stage(&cold, "aggregate_receipt_prepare", 1, 0);

    // Second read hits ReaderResources: zero file read, zero SHA-256, zero decode.
    let mut cached = ReaderPreparationProfile::default();
    let second = fixture.read(&cancelled, Some(&mut cached)).unwrap().unwrap();
    assert_eq!(source.proof(), second.proof());
    assert_eq!(identity_computation_count(), hashes);
    assert_eq!(cached.reused_sources, 1);
    assert_stage(&cached, "receipt_lookup", 1, 0);
    assert!(!cached.stages.contains_key("source_read"));
    assert!(!cached.stages.contains_key("source_hash"));
    assert!(!cached.stages.contains_key("decode"));

    // Prepared-frame hit: zero file read, zero SHA-256, zero decode.
    let mut unchanged = ReaderPreparationProfile::default();
    let hit = fixture.resolver.with_local_page_or_unchanged_profiled(
        EPISODE, REVISION, PAGE_ID, Some(source.proof()), &cancelled, &mut unchanged,
        |profile| &mut profile.stages,
        |_, _| -> Option<ValidatedGraySource> { panic!("Prepared hit must not consult source cache") },
        |_, _, _| -> std::result::Result<Option<(ValidatedImage, ValidatedGraySource)>, IntegrityError> {
            panic!("Prepared hit must not decode")
        },
    ).unwrap();
    assert!(matches!(hit, Some(None)));
    assert_eq!(identity_computation_count(), hashes);
    assert_stage(&unchanged, "receipt_lookup", 1, 0);
    assert!(!unchanged.stages.contains_key("source_read"));
    assert!(!unchanged.stages.contains_key("source_hash"));
}

#[test]
fn pre_cancelled_read_does_no_work() {
    let fixture = Fixture::new();
    let cancelled = AtomicBool::new(true);
    let mut profile = ReaderPreparationProfile::default();
    assert!(fixture.read(&cancelled, Some(&mut profile)).is_err());
    assert!(profile.stages.is_empty());
    assert!(fixture.current().is_some());
}

#[test]
fn truncated_or_corrupt_local_file_invalidates_receipt() {
    // Truncated file is caught by metadata size check without reading.
    let fixture = Fixture::new();
    let bytes = fs::read(&fixture.path).unwrap();
    fs::write(&fixture.path, &bytes[..bytes.len() / 2]).unwrap();
    assert!(fixture.read(&AtomicBool::new(false), None).unwrap().is_none());
    assert!(fixture.current().is_none());

    // Same-length corrupt bytes are caught on decode and invalidate the receipt.
    let fixture = Fixture::new();
    ReaderResources::shared().remove_digest(&fixture.receipt.sha256);
    let mut damaged = fs::read(&fixture.path).unwrap();
    damaged[0] ^= 0xff;
    fs::write(&fixture.path, &damaged).unwrap();
    assert!(fixture.read(&AtomicBool::new(false), None).unwrap().is_none());
    assert!(fixture.current().is_none());

    // Prepared-frame hit detects missing file and invalidates receipt.
    let fixture = Fixture::new();
    let proof = validate_image(&fs::read(&fixture.path).unwrap(), None).unwrap();
    fs::remove_file(&fixture.path).unwrap();
    let result = fixture.resolver.with_local_page_or_unchanged(
        EPISODE, REVISION, PAGE_ID, Some(&proof), &AtomicBool::new(false),
        |_| -> Option<ValidatedGraySource> { None },
        |_, _| -> std::result::Result<Option<(ValidatedImage, ValidatedGraySource)>, IntegrityError> {
            panic!("Missing file must not reach decode")
        },
    ).unwrap();
    assert!(result.is_none());
    assert!(fixture.current().is_none());
}
