//! Shared, bounded pixel buffer pool and decoded grayscale source cache.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use image::GrayImage;
use kindle_hw::weighted_lru::{OversizePolicy, WeightedLru};

use crate::image_integrity::{MAX_ENCODED_BYTES, MAX_SOURCE_PIXELS, ValidatedImage};

pub(crate) const DEFAULT_SOURCE_CACHE_BYTES: usize = 32 * 1024 * 1024;
const MAX_SOURCE_CACHE_ENTRIES: usize = 128;
const MIN_POOLED_BUFFER_BYTES: usize = 256 * 1024;
const MAX_POOLED_BUFFERS: usize = 4;
const MAX_POOLED_TOTAL_BYTES: usize = 16 * 1024 * 1024;

fn pixel_pool() -> &'static Arc<kindle_imaging::PixelBufferPool> {
    static POOL: OnceLock<Arc<kindle_imaging::PixelBufferPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        Arc::new(kindle_imaging::PixelBufferPool::new(
            MAX_POOLED_BUFFERS,
            MAX_POOLED_TOTAL_BYTES,
            MIN_POOLED_BUFFER_BYTES,
        ))
    })
}

pub(crate) fn pixel_buffer_pool() -> &'static kindle_imaging::PixelBufferPool {
    pixel_pool().as_ref()
}

pub(crate) fn take_pixel_buffer(len: usize) -> Vec<u8> {
    pixel_pool().take_filled(len, 0)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SourceIdentity {
    sha256: String,
    byte_len: u64,
    width: u32,
    height: u32,
    extension: &'static str,
}

impl SourceIdentity {
    fn from_proof(proof: &ValidatedImage) -> Option<Self> {
        let pixels = u64::from(proof.width()).checked_mul(u64::from(proof.height()))?;
        if proof.sha256().is_empty()
            || proof.byte_len() == 0
            || proof.byte_len() > MAX_ENCODED_BYTES
            || proof.width() == 0
            || proof.height() == 0
            || pixels > MAX_SOURCE_PIXELS
        {
            return None;
        }
        Some(Self {
            sha256: proof.sha256().to_owned(),
            byte_len: proof.byte_len(),
            width: proof.width(),
            height: proof.height(),
            extension: proof.extension,
        })
    }
}

struct CachedGraySource {
    proof: ValidatedImage,
    pixels: Arc<GrayImage>,
}

pub(crate) struct GraySourceCache {
    cache: WeightedLru<SourceIdentity, CachedGraySource>,
    by_digest: HashMap<String, Vec<SourceIdentity>>,
}

impl GraySourceCache {
    pub(crate) fn new(byte_budget: usize) -> Self {
        Self {
            cache: WeightedLru::new(byte_budget, Some(MAX_SOURCE_CACHE_ENTRIES)),
            by_digest: HashMap::new(),
        }
    }

    pub(crate) fn cached_source(&mut self, proof: &ValidatedImage) -> Option<Arc<GrayImage>> {
        let key = SourceIdentity::from_proof(proof)?;
        self.cache.get(&key).map(|entry| Arc::clone(&entry.pixels))
    }

    pub(crate) fn lookup_digest(&mut self, digest: &str) -> Option<(ValidatedImage, Arc<GrayImage>)> {
        if digest.is_empty() {
            return None;
        }
        let candidates = self.by_digest.get(digest)?.clone();
        for key in candidates {
            if let Some(entry) = self.cache.get(&key) {
                return Some((entry.proof.clone(), Arc::clone(&entry.pixels)));
            }
        }
        self.by_digest.remove(digest);
        None
    }

    pub(crate) fn insert(&mut self, proof: &ValidatedImage, source: Arc<GrayImage>) -> bool {
        let Some(key) = SourceIdentity::from_proof(proof) else {
            return false;
        };
        if source.width() != proof.width() || source.height() != proof.height() {
            return false;
        }
        let weight = source.as_raw().capacity().max(source.as_raw().len());
        let digest = key.sha256.clone();
        let outcome = self.cache.insert(
            key.clone(),
            CachedGraySource {
                proof: proof.clone(),
                pixels: source,
            },
            weight,
            OversizePolicy::RemoveExisting,
        );
        for (evicted_key, _) in outcome.evicted {
            if let Some(list) = self.by_digest.get_mut(&evicted_key.sha256) {
                list.retain(|k| k != &evicted_key);
                if list.is_empty() {
                    self.by_digest.remove(&evicted_key.sha256);
                }
            }
        }
        if outcome.inserted {
            let list = self.by_digest.entry(digest).or_default();
            if !list.contains(&key) {
                list.push(key);
            }
        }
        true
    }

    pub(crate) fn remove_digest(&mut self, digest: &str) -> usize {
        if digest.is_empty() {
            return 0;
        }
        let Some(keys) = self.by_digest.remove(digest) else {
            return 0;
        };
        let mut count = 0usize;
        for key in keys {
            if self.cache.remove(&key).is_some() {
                count += 1;
            }
        }
        count
    }

    pub(crate) fn clear(&mut self) {
        self.by_digest.clear();
        self.cache.clear();
    }
}

pub(crate) struct ReaderResources {
    sources: Mutex<GraySourceCache>,
}

impl ReaderResources {
    pub(crate) fn new(source_cache_bytes: usize) -> Self {
        Self {
            sources: Mutex::new(GraySourceCache::new(source_cache_bytes)),
        }
    }

    pub(crate) fn shared() -> &'static Self {
        static SHARED: OnceLock<ReaderResources> = OnceLock::new();
        SHARED.get_or_init(|| Self::new(DEFAULT_SOURCE_CACHE_BYTES))
    }

    pub(crate) fn lookup_digest(&self, digest: &str) -> Option<(ValidatedImage, Arc<GrayImage>)> {
        self.lock_sources().lookup_digest(digest)
    }

    pub(crate) fn insert_source(&self, proof: &ValidatedImage, source: Arc<GrayImage>) -> bool {
        self.lock_sources().insert(proof, source)
    }

    pub(crate) fn remove_digest(&self, digest: &str) -> usize {
        self.lock_sources().remove_digest(digest)
    }

    fn lock_sources(&self) -> MutexGuard<'_, GraySourceCache> {
        match self.sources.lock() {
            Ok(cache) => cache,
            Err(error) => {
                let mut cache = error.into_inner();
                cache.clear();
                self.sources.clear_poison();
                cache
            }
        }
    }
}
