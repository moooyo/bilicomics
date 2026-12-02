//! Content-only Gray8 direct-blit handle for full-screen comic reading frames.
//!
//! When the application is presenting an unobstructed, single-page reading
//! scene whose finalized 8-bit grayscale raster matches the panel dimensions,
//! the Kindle backend streams those pixels directly into `/dev/fb0` without
//! expanding to RGB8 or running Slint's software renderer. Any overlay, menu,
//! dialog, rotation mismatch, sleep screen, or demo fingerprint clears or
//! bypasses this slot and forces a complete Slint `NewBuffer` repaint.

use std::sync::{Arc, Mutex};

/// Immutable, finalized viewport-sized 8-bit grayscale frame.
#[derive(Clone, Debug)]
pub struct DirectGrayFrame {
    pub width: u32,
    pub height: u32,
    pub luma: Arc<Vec<u8>>,
}

impl DirectGrayFrame {
    pub(crate) fn same_content(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && Arc::ptr_eq(&self.luma, &other.luma)
    }
}

#[derive(Default)]
struct DirectState {
    revision: u64,
    frame: Option<DirectGrayFrame>,
}

/// Thread-safe handle connecting application-level content-only reader state
/// to the Kindle event loop's direct framebuffer path.
#[derive(Clone, Default)]
pub struct DirectReaderFrameHandle {
    state: Arc<Mutex<DirectState>>,
}

impl DirectReaderFrameHandle {
    /// Install or clear the current content-only Gray8 reading frame.
    /// Repeated calls with the exact same `Arc` allocation are no-ops.
    pub fn set(&self, frame: Option<DirectGrayFrame>) {
        let mut guard = self.state.lock().expect("direct reader frame lock poisoned");
        let unchanged = match (&guard.frame, &frame) {
            (None, None) => true,
            (Some(cur), Some(next)) => cur.same_content(next),
            _ => false,
        };
        if !unchanged {
            guard.revision = guard.revision.wrapping_add(1);
            guard.frame = frame;
        }
    }

    pub(crate) fn snapshot(&self) -> (u64, Option<DirectGrayFrame>) {
        let guard = self.state.lock().expect("direct reader frame lock poisoned");
        (guard.revision, guard.frame.clone())
    }
}

/// Return true iff every byte is strictly `0x00` or `0xFF`.
///
/// For any 8-bit byte `b`, all 8 bits are equal (`0x00` or `0xFF`) if and only
/// if every adjacent bit pair matches: `((b ^ (b >> 1)) & 0x7F) == 0`. Masking
/// with `0x7F` prevents cross-byte borrow when checking 8 bytes per word.
pub(crate) fn all_binary_bytes(bytes: &[u8]) -> bool {
    const MASK: u64 = 0x7F7F_7F7F_7F7F_7F7F;
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_ne_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3],
            chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        if ((word ^ (word >> 1)) & MASK) != 0 {
            return false;
        }
    }
    chunks.remainder().iter().all(|&b| b == 0 || b == 255)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_binary_bytes_matches_scalar_for_all_256_values_and_positions() {
        assert!(all_binary_bytes(&[]));
        assert!(all_binary_bytes(&[0, 255, 0, 255, 255, 0, 0, 255, 0, 255]));
        for pos in 0usize..17 {
            for val in 0u8..=255 {
                let mut buf = vec![0xFFu8; 17];
                if pos % 2 == 0 {
                    buf[pos.saturating_sub(1)] = 0x00;
                }
                buf[pos] = val;
                let expected = val == 0 || val == 255;
                assert_eq!(all_binary_bytes(&buf), expected, "mismatch at pos={pos}, val={val:#04x}");
            }
        }
    }

    #[test]
    fn handle_only_bumps_revision_when_frame_changes() {
        let handle = DirectReaderFrameHandle::default();
        assert_eq!(handle.snapshot().0, 0);
        handle.set(None);
        assert_eq!(handle.snapshot().0, 0);
        let luma = Arc::new(vec![0u8, 255, 255, 0]);
        let frame = DirectGrayFrame { width: 2, height: 2, luma: luma.clone() };
        handle.set(Some(frame.clone()));
        assert_eq!(handle.snapshot().0, 1);
        handle.set(Some(frame));
        assert_eq!(handle.snapshot().0, 1);
        let other = DirectGrayFrame { width: 2, height: 2, luma: Arc::new(vec![0u8, 255, 255, 0]) };
        handle.set(Some(other));
        assert_eq!(handle.snapshot().0, 2);
        handle.set(None);
        assert_eq!(handle.snapshot().0, 3);
    }
}
