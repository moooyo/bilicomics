//! Shared, bounded pixel buffer pool for image decoding.

use std::sync::{Arc, OnceLock};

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
