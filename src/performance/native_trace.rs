//! BiliComics-owned native startup/frame observation types decoupled from the
//! underlying `slint-backend-kindle` implementation.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShelfState {
    Ready,
    Empty,
    SignedOut,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShelfRenderScene {
    Booting,
    Blocked,
    Other,
    Shelf(ShelfState),
}

impl ShelfRenderScene {
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::Booting => 0,
            Self::Blocked => 1,
            Self::Other => 2,
            Self::Shelf(ShelfState::Ready) => 3,
            Self::Shelf(ShelfState::Empty) => 4,
            Self::Shelf(ShelfState::SignedOut) => 5,
        }
    }

    pub const fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Booting,
            1 => Self::Blocked,
            3 => Self::Shelf(ShelfState::Ready),
            4 => Self::Shelf(ShelfState::Empty),
            5 => Self::Shelf(ShelfState::SignedOut),
            _ => Self::Other,
        }
    }
}

/// Lock-free atomic snapshot of the current UI [`ShelfRenderScene`] updated on
/// the UI thread and read by `Send` `FrameObserver` callbacks.
#[derive(Clone)]
pub struct SharedShelfScene(Arc<AtomicU8>);

impl Default for SharedShelfScene {
    fn default() -> Self {
        Self(Arc::new(AtomicU8::new(ShelfRenderScene::Booting.to_u8())))
    }
}

impl SharedShelfScene {
    pub fn set(&self, scene: ShelfRenderScene) {
        self.0.store(scene.to_u8(), Ordering::Release);
    }

    pub fn get(&self) -> ShelfRenderScene {
        ShelfRenderScene::from_u8(self.0.load(Ordering::Acquire))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShelfRenderOrder {
    InitialFill,
    WaitFirst,
    PrivateRenderFirst,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShelfRenderSubmission {
    pub update_marker: u32,
    pub submitted_monotonic_ns: u64,
    pub completed_monotonic_ns: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShelfRenderSample {
    pub shelf_state: ShelfState,
    pub render_sequence: u64,
    pub render_order: ShelfRenderOrder,
    pub rendered_monotonic_ns: Option<u64>,
    pub submission: Option<ShelfRenderSubmission>,
}

/// Compact native frame summary captured from `slint_backend_kindle::FrameObserver`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeFrameSample {
    pub render_sequence: u64,
    pub reader_operation_id: Option<u64>,
    pub rendered_monotonic_ns: u64,
    pub submitted_monotonic_ns: u64,
    pub completed_monotonic_ns: Option<u64>,
    pub update_marker: u32,
    pub initial_frame: bool,
    pub full_refresh: bool,
    pub direct_gray: bool,
    pub flashing: bool,
    pub waveform: &'static str,
    pub dirty_rect: Option<[i64; 4]>,
}

/// A first-frame signal can be armed once, before its submission or retirement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FirstFrameSignalError {
    AlreadyArmed,
    Retired,
}

impl fmt::Display for FirstFrameSignalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::AlreadyArmed => "the first-frame signal is already armed",
            Self::Retired => "the first-frame signal has been retired",
        })
    }
}

impl std::error::Error for FirstFrameSignalError {}

/// A validated initial full SEND, not a completion or input-readiness signal.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FirstFrameNotice {
    pub accepted_monotonic_ns: Option<u64>,
}

#[derive(Default)]
struct SignalInner {
    sender: Mutex<Option<Sender<FirstFrameNotice>>>,
    retired: AtomicBool,
}

/// Thread-safe, one-shot background admission handle fed by `FrameObserver`.
#[derive(Clone, Default)]
pub struct FirstFrameSignalHandle {
    inner: Arc<SignalInner>,
}

impl FirstFrameSignalHandle {
    pub fn arm(&self, sender: Sender<FirstFrameNotice>) -> Result<(), FirstFrameSignalError> {
        if self.inner.retired.load(Ordering::Acquire) {
            return Err(FirstFrameSignalError::Retired);
        }
        let mut slot = self.inner.sender.lock().expect("first-frame signal lock poisoned");
        if self.inner.retired.load(Ordering::Acquire) {
            return Err(FirstFrameSignalError::Retired);
        }
        if slot.is_some() {
            return Err(FirstFrameSignalError::AlreadyArmed);
        }
        *slot = Some(sender);
        Ok(())
    }

    pub fn retire(&self) {
        self.inner.retired.store(true, Ordering::Release);
        if let Ok(mut slot) = self.inner.sender.lock() {
            drop(slot.take());
        }
    }

    pub fn submitted(&self, notice: FirstFrameNotice) {
        if self.inner.retired.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Ok(mut slot) = self.inner.sender.lock()
            && let Some(sender) = slot.take()
        {
            let _ = sender.send(notice);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, TryRecvError};

    #[test]
    fn shared_shelf_scene_roundtrips_every_variant() {
        let shared = SharedShelfScene::default();
        assert_eq!(shared.get(), ShelfRenderScene::Booting);
        for scene in [
            ShelfRenderScene::Booting,
            ShelfRenderScene::Blocked,
            ShelfRenderScene::Other,
            ShelfRenderScene::Shelf(ShelfState::Ready),
            ShelfRenderScene::Shelf(ShelfState::Empty),
            ShelfRenderScene::Shelf(ShelfState::SignedOut),
        ] {
            shared.set(scene);
            assert_eq!(shared.get(), scene);
        }
    }

    #[test]
    fn first_frame_signal_delivers_once_and_cannot_be_rearmed() {
        let signal = FirstFrameSignalHandle::default();
        let clone = signal.clone();
        let (tx, rx) = mpsc::channel();
        signal.arm(tx).unwrap();
        let (dup_tx, dup_rx) = mpsc::channel();
        assert_eq!(clone.arm(dup_tx), Err(FirstFrameSignalError::AlreadyArmed));
        assert_eq!(dup_rx.try_recv(), Err(TryRecvError::Disconnected));

        let notice = FirstFrameNotice { accepted_monotonic_ns: Some(42) };
        clone.submitted(notice);
        assert_eq!(rx.try_recv(), Ok(notice));
        signal.submitted(FirstFrameNotice::default());
        assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
        let (late_tx, _) = mpsc::channel();
        assert_eq!(signal.arm(late_tx), Err(FirstFrameSignalError::Retired));
    }
}
