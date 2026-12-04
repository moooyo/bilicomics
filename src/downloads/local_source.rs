//! Direct receipt-backed local page resolution without redundant re-hashing.

use super::{
    IntegrityFailureKind, LocalPageResolver, MAX_IMAGE_BYTES, MAX_SOURCE_PIXELS,
    PageReceipt, ReceiptValidationUnavailable, Store, cancelled,
    mark_unverifiable_records, publication_lock, receipt_path,
};
use crate::image_integrity::{IntegrityError, ValidatedImage, profile};
use crate::performance::{Span, StageMap};
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    fs::{self, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

impl LocalPageResolver {
    /// Resolve a receipt-backed local page:
    /// - Returns `Ok(None)` if the receipt or file is missing/invalid.
    /// - Returns `Ok(Some(None))` when `previous` already matches the receipt
    ///   and the file still exists with the expected byte length (zero read, zero hash).
    /// - Checks `lookup_cached` before opening/reading the file (zero read on cache hit).
    /// - Otherwise reads the file once and passes its bytes to `prepare` without re-hashing.
    pub(crate) fn with_local_page_or_unchanged<T>(
        &self,
        episode_id: &str,
        revision: &str,
        page_id: &str,
        previous: Option<&ValidatedImage>,
        cancellation: &AtomicBool,
        lookup_cached: impl FnOnce(&PageReceipt) -> Option<T>,
        prepare: impl FnOnce(&PageReceipt, &[u8]) -> std::result::Result<Option<(ValidatedImage, T)>, IntegrityError>,
    ) -> Result<Option<Option<T>>> {
        self.with_local_page_inner(
            episode_id, revision, page_id, previous, cancellation,
            None::<&mut StageMap>, |profile| profile,
            |receipt, _| lookup_cached(receipt),
            |receipt, encoded, _| prepare(receipt, encoded),
        )
    }

    /// Profiled counterpart of `with_local_page_or_unchanged`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_local_page_or_unchanged_profiled<T, P>(
        &self,
        episode_id: &str,
        revision: &str,
        page_id: &str,
        previous: Option<&ValidatedImage>,
        cancellation: &AtomicBool,
        context: &mut P,
        stages: fn(&mut P) -> &mut StageMap,
        lookup_cached: impl FnOnce(&PageReceipt, &mut P) -> Option<T>,
        prepare: impl FnOnce(&PageReceipt, &[u8], &mut P) -> std::result::Result<Option<(ValidatedImage, T)>, IntegrityError>,
    ) -> Result<Option<Option<T>>> {
        self.with_local_page_inner(
            episode_id, revision, page_id, previous, cancellation,
            Some(context), stages,
            |receipt, context| lookup_cached(receipt, context.expect("profiled resolver owns context")),
            |receipt, encoded, context| prepare(receipt, encoded, context.expect("profiled resolver owns context")),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_local_page_inner<T, P>(
        &self,
        episode_id: &str,
        revision: &str,
        page_id: &str,
        previous: Option<&ValidatedImage>,
        cancellation: &AtomicBool,
        mut context: Option<&mut P>,
        stages: fn(&mut P) -> &mut StageMap,
        lookup_cached: impl FnOnce(&PageReceipt, Option<&mut P>) -> Option<T>,
        prepare: impl FnOnce(&PageReceipt, &[u8], Option<&mut P>) -> std::result::Result<Option<(ValidatedImage, T)>, IntegrityError>,
    ) -> Result<Option<Option<T>>> {
        check_cancelled(cancellation)?;
        let opened = {
            let mut timing = context.as_deref_mut().map(stages);
            profile::measure(&mut timing, "receipt_lookup", || -> Result<_> {
                let publication = publication_lock();
                let _guard = publication.lock().map_err(|_| anyhow!("page publication lock failed"))?;
                self.with_store(|store| {
                    check_cancelled(cancellation)?;
                    lookup_receipt_file(store, &self.account, &self.pages, episode_id, revision, page_id)
                })
            }, Result::is_ok)
        }?;
        let Some((receipt, path)) = opened else { return Ok(None); };

        // Prepared-frame hit: receipt and on-disk file size still match.
        let matches_previous = previous.is_some_and(|proof| {
            proof.byte_len() == receipt.bytes
                && proof.width() == receipt.width
                && proof.height() == receipt.height
                && proof.sha256().eq_ignore_ascii_case(&receipt.sha256)
        });
        if matches_previous {
            let prepare_started = context.as_ref().map(|_| Span::start());
            check_cancelled(cancellation)?;
            finish_resolver_stage(&mut context, stages, "aggregate_receipt_prepare", prepare_started, true);
            return Ok(Some(None));
        }

        // In-memory decoded source cache hit: avoid reading or decoding the file.
        if let Some(cached) = lookup_cached(&receipt, context.as_deref_mut()) {
            let prepare_started = context.as_ref().map(|_| Span::start());
            check_cancelled(cancellation)?;
            finish_resolver_stage(&mut context, stages, "aggregate_receipt_prepare", prepare_started, true);
            return Ok(Some(Some(cached)));
        }

        // Cold read: open and read the committed content-addressed file once, then decode.
        let Some(encoded) = read_page_bytes(&path, &receipt, cancellation, context.as_deref_mut().map(stages))? else {
            self.invalidate(episode_id, revision, page_id)?;
            return Ok(None);
        };

        let prepare_started = context.as_ref().map(|_| Span::start());
        let prepared = prepare(&receipt, &encoded, context.as_deref_mut());
        check_cancelled(cancellation)?;
        match prepared {
            Ok(Some((proof, value))) => {
                if proof.width() != receipt.width || proof.height() != receipt.height {
                    finish_resolver_stage(&mut context, stages, "aggregate_receipt_prepare", prepare_started, false);
                    self.invalidate(episode_id, revision, page_id)?;
                    return Ok(None);
                }
                finish_resolver_stage(&mut context, stages, "aggregate_receipt_prepare", prepare_started, true);
                Ok(Some(Some(value)))
            }
            Ok(None) => {
                finish_resolver_stage(&mut context, stages, "aggregate_receipt_prepare", prepare_started, false);
                Err(cancelled().into())
            }
            Err(error) => {
                finish_resolver_stage(&mut context, stages, "aggregate_receipt_prepare", prepare_started, false);
                match error.kind {
                    IntegrityFailureKind::Unsupported | IntegrityFailureKind::ResourceLimit => {
                        let failure = ReceiptValidationUnavailable { kind: error.kind, code: error.code };
                        let marked = {
                            let publication = publication_lock();
                            let _guard = publication.lock().map_err(|_| anyhow!("page publication lock failed"))?;
                            self.with_store(|store| {
                                mark_unverifiable_records(store, &self.account, &receipt, &failure, false)
                            })?
                        };
                        if marked {
                            return Err(failure.into());
                        }
                    }
                    IntegrityFailureKind::Corrupt => {
                        self.invalidate(episode_id, revision, page_id)?;
                    }
                }
                Ok(None)
            }
        }
    }

    fn invalidate(&self, episode_id: &str, revision: &str, page_id: &str) -> Result<()> {
        let publication = publication_lock();
        let _guard = publication.lock().map_err(|_| anyhow!("page publication lock failed"))?;
        self.with_store(|store| store.invalidate_page(&self.account, episode_id, revision, page_id))
    }

    fn with_store<T>(&self, apply: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        let mut connection = self.connection.lock().map_err(|_| anyhow!("local page connection lock failed"))?;
        if connection.is_none() { *connection = Some(Store::open(&self.database)?); }
        apply(connection.as_ref().context("The local page connection is unavailable")?)
    }
}

fn lookup_receipt_file(
    store: &Store, account: &str, root: &Path, episode_id: &str, revision: &str, page_id: &str,
) -> Result<Option<(PageReceipt, PathBuf)>> {
    let Some(receipt) = store.page_receipt(account, episode_id, revision, page_id)? else {
        return Ok(None);
    };
    let path = receipt_path(root, &receipt.file_name)?;
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("Inspect the local page object"),
    };
    if metadata.as_ref().is_none_or(|metadata| {
        !metadata.is_file() || metadata.file_type().is_symlink()
            || metadata.len() != receipt.bytes || receipt.bytes == 0 || receipt.width == 0 || receipt.height == 0
    }) {
        store.invalidate_page(account, episode_id, revision, page_id)?;
        return Ok(None);
    }
    let limit = if receipt.bytes > MAX_IMAGE_BYTES { Some("image_size_limit") }
        else if u64::from(receipt.width) * u64::from(receipt.height) > MAX_SOURCE_PIXELS { Some("image_pixel_limit") }
        else { None };
    if let Some(code) = limit {
        let failure = ReceiptValidationUnavailable { kind: IntegrityFailureKind::ResourceLimit, code };
        if mark_unverifiable_records(store, account, &receipt, &failure, false)? {
            return Err(failure.into());
        }
        return Ok(None);
    }
    Ok(Some((receipt, path)))
}

fn read_page_bytes(
    path: &Path, receipt: &PageReceipt, cancellation: &AtomicBool, mut timing: Option<&mut StageMap>,
) -> Result<Option<Vec<u8>>> {
    profile::measure(&mut timing, "source_read", || -> Result<_> {
        check_cancelled(cancellation)?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW);
        let mut file = match options.open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("Open the local page object"),
        };
        let expected_len = usize::try_from(receipt.bytes)
            .context("Local page object exceeds the address space")?;
        let mut encoded = Vec::new();
        encoded.try_reserve_exact(expected_len).context("Allocate buffer for the local page object")?;
        encoded.resize(expected_len, 0);
        let mut filled = 0usize;
        while filled < expected_len {
            check_cancelled(cancellation)?;
            let end = (filled + 64 * 1024).min(expected_len);
            let count = file.read(&mut encoded[filled..end]).context("Read the local page object")?;
            if count == 0 { return Ok(None); }
            filled += count;
        }
        check_cancelled(cancellation)?;
        let mut extra = [0u8; 1];
        if file.read(&mut extra).context("Read the local page object")? != 0 {
            return Ok(None);
        }
        Ok(Some(encoded))
    }, |result| matches!(result, Ok(Some(_))))
}

fn finish_resolver_stage<P>(
    context: &mut Option<&mut P>, stages: fn(&mut P) -> &mut StageMap,
    stage: &'static str, span: Option<Span>, completed: bool,
) {
    if let (Some(context), Some(span)) = (context.as_deref_mut(), span) {
        stages(context).entry(stage).or_default().record(span.finish(), completed);
    }
}

fn check_cancelled(cancellation: &AtomicBool) -> Result<()> {
    ensure!(!cancellation.load(Ordering::Acquire), cancelled());
    Ok(())
}

#[cfg(test)]
#[path = "local_source_tests.rs"]
mod tests;
