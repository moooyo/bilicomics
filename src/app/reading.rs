use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    rc::Rc,
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

#[path = "prepared_pixels.rs"]
mod prepared_pixels;
use prepared_pixels::PreparedPixels;

use super::{App, Preferences, deserialize_dither_method, display_order, hex_digest,
    normalized_dither_method, now, selected_spatial_dither, spatial_dither_note, tr};
use crate::{
    demo::DemoData,
    domain::{ComicDetail, Episode, EpisodeAccess, ImageIndex, PageDescriptor, ReadingAnchor},
    downloads::{DownloadEvent, DownloadEventKind, DownloadRequest, LocalPageResolver},
    i18n,
    performance::{Operation, Span},
    platform::{DirectReaderFrame, ReaderRefreshScene, RefreshKind, RefreshPlan, RefreshReason, RefreshRect},
    reader::{DisplayMode, FitMode, NormalizedRect, PageDirection, ReaderCore, ReaderMove, ReaderSettings,
        RenderedLumaPage, SpatialDither, Viewport},
    source::ErrorKind,
    store::{DownloadRecord, DownloadStatus},
    ui::{AppWindow, AuthModel, ComicChapterItem, ReaderChapter, ReaderModel, ReaderThumbnail, ShellModel},
};

const MAX_QUEUED_INTENTS: usize = 32;
const NEXT_FRAME_BYTES: u64 = 32 * 1024 * 1024;
const READER_RASTER_VERSION: u32 = 2;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct SavedReaderPreferences {
    mode: String,
    fit: String,
    direction: String,
    every: String,
    refresh_mode: String,
    landscape: String,
    cover_alone: bool,
    dither: bool,
    #[serde(deserialize_with = "deserialize_dither_method")]
    dither_method: String,
    footer: bool,
}

impl Default for SavedReaderPreferences {
    fn default() -> Self { Self::from(&Preferences::default()) }
}

impl From<&Preferences> for SavedReaderPreferences {
    fn from(value: &Preferences) -> Self {
        Self { mode: value.mode.clone(), fit: value.fit.clone(), direction: value.direction.clone(),
            every: value.every.clone(), refresh_mode: value.refresh_mode.clone(), landscape: value.landscape.clone(), cover_alone: value.cover_alone,
            dither: value.dither, dither_method: normalized_dither_method(&value.dither_method).into(),
            footer: value.footer }
    }
}

#[derive(Clone, Debug)]
struct ChapterDirectory {
    page: usize,
    pages: usize,
    capacity: usize,
    filter: String,
    descending: bool,
    follow_current: bool,
}

impl Default for ChapterDirectory {
    fn default() -> Self {
        Self { page: 1, pages: 1, capacity: 14, filter: "all".into(), descending: false, follow_current: true }
    }
}

struct ChapterDirectorySelection<'a> {
    episodes: Vec<&'a Episode>,
    page: usize,
    pages: usize,
    capacity: usize,
}

struct ChapterDirectoryPage {
    rows: Vec<ReaderChapter>,
    catalog_rows: Vec<ComicChapterItem>,
    page: usize,
    pages: usize,
    capacity: usize,
}

pub(super) struct ReadingState {
    comic_id: String,
    episode_id: String,
    detail: Option<ComicDetail>,
    original_index: Option<ImageIndex>,
    pending_index: Option<ImageIndex>,
    core: Option<ReaderCore>,
    presented_core: Option<ReaderCore>,
    presented_strip: bool,
    saved: SavedReaderPreferences,
    generation: u64,
    version: u64,
    rendering: bool,
    rendering_version: Option<u64>,
    requested_viewport: Option<Viewport>,
    rendering_viewport: Option<Viewport>,
    presented_viewport: Option<Viewport>,
    render_again: bool,
    render_after_sleep: bool,
    render_started: Option<Instant>,
    missing_pages: Vec<usize>,
    cancelled: Arc<AtomicBool>,
    render_cancelled: Arc<AtomicBool>,
    next_frame: NextFrameSlot,
    next_frame_retry_pending: bool,
    next_frame_waiting_for_idle: bool,
    next_frame_deferred: bool,
    ahead_frame: NextFrameSlot,
    ahead_frame_pending: bool,
    reader_view_deferred: bool,
    prepared_cache: VecDeque<CachedPreparedFrame>,
    presented_proof: Option<(crate::image_integrity::ValidatedImage, crate::reader::SourcePreparation, Option<SourceStamp>)>,
    cover_activity_version: u64,
    cover_presented_version: u64,
    queued: VecDeque<(String, String, Option<Operation>)>,
    performance_request: Option<Operation>,
    performance_presented: Option<Operation>,
    performance_model_id: Option<u64>,
    page: slint::Image,
    page_raster: Option<Raster>,
    second_page: slint::Image,
    overview: slint::Image,
    metadata: FrameMetadata,
    loading: bool,
    error: Option<String>,
    menu: bool,
    sheet: String,
    directory: ChapterDirectory,
    guidance: bool,
    paged_anchor: Option<ReadingAnchor>,
    demo_strip: bool,
    history_sent: bool,
    last_dark_fraction: Option<f32>,
    brightness: Option<u8>,
    warmth: Option<u8>,
    light_busy: bool,
    light_version: u64,
    page_resolver: Option<LocalPageResolver>,
    acquisition: Option<ReaderAcquisition>,
    prefetch_retry: bool,
    prefetch_held_after_sleep: bool,
    grid_page: usize,
    thumbnails: Vec<ReaderThumbnail>,
    thumbnail_plan: Option<ThumbnailPlan>,
    thumbnail_proofs: BTreeMap<usize, crate::image_integrity::ValidatedImage>,
    thumbnail_cancelled: Arc<AtomicBool>,
    thumbnail_model: Rc<VecModel<ReaderThumbnail>>,
    chapter_model: Rc<VecModel<ReaderChapter>>,
    catalog_chapter_model: Rc<VecModel<ComicChapterItem>>,
    thumbnails_pending: bool,
    thumbnail_version: u64,
    thumbnails_rendering: bool,
    thumbnails_again: bool,
}

impl Drop for ReadingState {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.render_cancelled.store(true, Ordering::Release);
        self.next_frame.cancel();
        self.ahead_frame.cancel();
        self.prepared_cache.clear();
        self.thumbnail_cancelled.store(true, Ordering::Release);
    }
}

impl ReadingState {
    fn pending(comic_id: String, episode_id: String, generation: u64, saved: SavedReaderPreferences, guidance: bool, demo: bool) -> Self {
        Self { comic_id, episode_id, detail: None, original_index: None, pending_index: None,
            core: None, presented_core: None, presented_strip: false,
            saved, generation, version: 1, rendering: false, rendering_version: None,
            requested_viewport: None, rendering_viewport: None, presented_viewport: None,
            render_again: false, render_after_sleep: false,
            render_started: None, missing_pages: Vec::new(),
            cancelled: Arc::new(AtomicBool::new(false)), render_cancelled: Arc::new(AtomicBool::new(false)),
            next_frame: NextFrameSlot::Empty, next_frame_retry_pending: false,
            next_frame_waiting_for_idle: false, next_frame_deferred: false,
            ahead_frame: NextFrameSlot::Empty, ahead_frame_pending: false,
            reader_view_deferred: false, prepared_cache: VecDeque::new(), presented_proof: None,
            cover_activity_version: 0, cover_presented_version: 0,
            queued: VecDeque::new(), performance_request: None,
            performance_presented: None, performance_model_id: None,
            page: slint::Image::default(), page_raster: None, second_page: slint::Image::default(), overview: slint::Image::default(),
            metadata: FrameMetadata::default(), loading: true, error: None, menu: false, sheet: String::new(),
            directory: ChapterDirectory::default(),
            guidance, paged_anchor: None, demo_strip: false, history_sent: false, last_dark_fraction: None,
            brightness: demo.then_some(12), warmth: demo.then_some(8), light_busy: false, light_version: 0,
            page_resolver: None, acquisition: None, prefetch_retry: false, prefetch_held_after_sleep: false, grid_page: 1,
            thumbnails: Vec::new(), thumbnail_plan: None, thumbnail_proofs: BTreeMap::new(),
            thumbnail_cancelled: Arc::new(AtomicBool::new(false)),
            thumbnail_model: Rc::new(VecModel::from(Vec::new())),
            chapter_model: Rc::new(VecModel::from(Vec::new())),
            catalog_chapter_model: Rc::new(VecModel::from(Vec::new())), thumbnails_pending: false,
            thumbnail_version: 0, thumbnails_rendering: false, thumbnails_again: false }
    }

    fn episode(&self) -> Option<&Episode> {
        self.detail.as_ref()?.episodes.iter().find(|episode| episode.id == self.episode_id)
    }

    fn next_episode(&self) -> Option<&Episode> {
        let detail = self.detail.as_ref()?;
        let position = detail.episodes.iter().position(|episode| episode.id == self.episode_id)?;
        detail.episodes.get(position + 1)
    }

    fn visible_core(&self) -> Option<&ReaderCore> {
        self.presented_core.as_ref().or(self.core.as_ref())
    }

    fn displayed_anchor(&self, timestamp: i64) -> Option<(ReadingAnchor, bool)> {
        if let Some(core) = &self.presented_core {
            Some((core.anchor(timestamp), self.presented_strip))
        } else {
            self.paged_anchor.clone().map(|mut anchor| {
                anchor.updated_at = timestamp;
                (anchor, false)
            })
        }
    }

    fn has_presented_page(&self) -> bool {
        self.page_raster.is_some() || self.page.size().width > 0
    }

    fn page_dimensions(&self) -> (u32, u32) {
        if let Some(raster) = self.page_raster.as_ref() {
            (raster.width, raster.height)
        } else {
            let size = self.page.size();
            (size.width, size.height)
        }
    }

    fn retain_frame_during_preparation(&self) -> bool {
        self.presented_core.as_ref().is_some_and(|core| !core.is_transition())
            && self.has_presented_page() && self.missing_pages.is_empty()
            && self.error.is_none()
    }

    fn displayed_dither_settings(&self) -> Option<&ReaderSettings> {
        let core = self.presented_core.as_ref()?;
        let expired = self.episode().is_some_and(|episode| !episode.readable_at(now()));
        if core.is_transition() || !self.has_presented_page() || expired
            || self.error.is_some() && !self.loading
            || self.loading && !self.retain_frame_during_preparation() { return None; }
        Some(core.settings())
    }

    fn thumbnail_dithering(&self) -> (bool, bool, Option<SpatialDither>) {
        self.displayed_dither_settings().map_or((self.saved.dither, false,
            Some(selected_spatial_dither(self.saved.dither, &self.saved.dither_method))),
            |settings| (settings.dither, settings.uses_hardware_dither(), settings.spatial_dither))
    }

    fn preparation_feedback_due(&self) -> bool {
        self.loading && self.retain_frame_during_preparation()
            && self.render_started.is_some_and(|started| started.elapsed() >= Duration::from_millis(600))
    }

    fn unobstructed_content_scene(&self) -> bool {
        let Some(core) = self.presented_core.as_ref() else { return false; };
        let expired = self.episode().is_some_and(|episode| !episode.readable_at(now()));
        let loading_overlay = self.loading && (!self.retain_frame_during_preparation() || self.preparation_feedback_due());
        let guidance = self.guidance && !self.loading && self.error.is_none();
        let error = expired || self.error.is_some() && !self.loading;
        !(core.is_transition() || !self.has_presented_page() || self.menu || !self.sheet.is_empty()
            || guidance || error || loading_overlay)
    }

    fn refresh_scene(&self) -> ReaderRefreshScene {
        let Some(core) = self.presented_core.as_ref() else { return ReaderRefreshScene::Normal; };
        if !core.settings().fast_mode { return ReaderRefreshScene::Normal; }
        if self.unobstructed_content_scene() { ReaderRefreshScene::FastContent }
        else { ReaderRefreshScene::FastOverlay }
    }

    /// Cancel only the target actually owned by this render job. Notifications
    /// for the same version still coalesce without revoking useful work.
    fn cancel_obsolete_render(&self) -> bool {
        self.rendering && self.rendering_version.is_some_and(|version| version != self.version)
            && !self.render_cancelled.swap(true, Ordering::AcqRel)
    }

    fn depends_on_download(&self, event: &DownloadEvent) -> bool {
        let Some(core) = self.core.as_ref() else { return false; };
        let visible = reader_visible_pages(core);
        match &event.kind {
            DownloadEventKind::PageReady { episode_id, revision, page_id, page_index, .. } => {
                episode_id == &self.episode_id && revision == &core.index().revision
                    && visible.contains(page_index)
                    && core.index().images.get(*page_index).is_some_and(|page| &page.id == page_id)
            },
            DownloadEventKind::IndexReady { index } => index.episode_id == self.episode_id
                && index.revision == core.index().revision,
            DownloadEventKind::PrefetchReady | DownloadEventKind::Completed | DownloadEventKind::Failed { .. } => {
                self.acquisition.as_ref().is_some_and(|request| request.task_id == event.task_id
                    && request.task_generation == event.generation && request.reader_generation == self.generation
                    && request.revision == core.index().revision && request.visible == visible)
            },
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct FrameMetadata {
    overlap: bool,
    ratio: f32,
    focus_x: f32,
    focus_y: f32,
    focus_width: f32,
    focus_height: f32,
    left_page: i32,
    right_page: i32,
}

#[derive(Clone)]
struct Raster { pixels: PreparedPixels, width: u32, height: u32 }

struct RawRaster { luma: Vec<u8>, width: u32, height: u32 }

fn reader_trace_geometry(core: &ReaderCore) -> serde_json::Value {
    serde_json::json!({
        "fit": core.settings().fit.as_str(), "mode": core.settings().mode,
        "zoom_ratio": core.settings().zoom_ratio, "rotation": core.settings().rotation,
        "source_page": core.page_index() + 1, "source_crop": core.crop_index(),
        "crop_count": core.crop_count(), "spread": core.is_spread(),
    })
}

pub(super) struct ReaderSleepLease {
    pub(super) generation: u64,
    pub(super) episode_id: String,
    pub(super) revision: String,
    pub(super) task_id: Option<String>,
    pub(super) task_generation: Option<u64>,
}

#[derive(Clone, Debug)]
struct ReaderAcquisition {
    task_id: String,
    task_generation: u64,
    reader_generation: u64,
    revision: String,
    visible: Vec<usize>,
    requested: Vec<usize>,
}

impl ReaderAcquisition {
    fn failed_for(&self, record: &DownloadRecord, reader_generation: u64, episode_id: &str,
        revision: &str, visible: &[usize], missing: &[usize], require_all: bool) -> bool {
        !missing.is_empty()
            && self.reader_generation == reader_generation
            && self.revision == revision
            && self.visible == visible
            && record.id == self.task_id
            && record.generation == self.task_generation
            && record.episode_id == episode_id
            && record.revision == revision
            && !record.retained
            && record.status == DownloadStatus::Failed
            && if require_all { missing.iter().all(|page| self.requested.contains(page)) }
                else { missing.iter().any(|page| self.requested.contains(page)) }
    }
}

struct PreparedFrame {
    page: Raster,
    second: Option<Raster>,
    overview: Option<Raster>,
    metadata: FrameMetadata,
    dark_fraction: f32,
}

impl PreparedFrame {
    fn pixel_bytes(&self) -> u64 {
        // Missing slots repeat the first allocation only for deduplicated counting.
        prepared_pixels::unique_pixel_bytes(&[&self.page.pixels,
            self.second.as_ref().map_or(&self.page.pixels, |raster| &raster.pixels),
            self.overview.as_ref().map_or(&self.page.pixels, |raster| &raster.pixels)])
    }
}

struct RawFrame {
    page: RawRaster,
    second: Option<RawRaster>,
    overview: Option<RawRaster>,
    metadata: FrameMetadata,
    dark_fraction: f32,
}

impl RawFrame {
    fn pixel_capacity(&self) -> u64 {
        (self.page.luma.len() as u64).saturating_mul(3)
            .saturating_add(self.second.as_ref().map_or(0, |raster| (raster.luma.len() as u64).saturating_mul(3)))
            .saturating_add(self.overview.as_ref().map_or(0, |raster| (raster.luma.len() as u64).saturating_mul(3)))
    }
}

enum RawOutcome { Ready(RawFrame), Missing(Vec<usize>), Cancelled }

/// Lightweight in-memory validity token attached to a verified single-page
/// prepared frame so Kindle direct-write page turns can apply already-verified
/// RAM pixels synchronously without a Tokio worker or wakeup-pipe round-trip.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SourceStamp {
    Account {
        receipt_generation: u64,
    },
    Demo {
        path: PathBuf,
        len: u64,
        modified: Option<std::time::SystemTime>,
    },
}

fn capture_source_stamp(
    files: &ReaderFiles,
    index: &ImageIndex,
    position: usize,
    receipt_generation_before: u64,
) -> Option<SourceStamp> {
    match files {
        ReaderFiles::Account(_) => Some(SourceStamp::Account {
            receipt_generation: receipt_generation_before,
        }),
        ReaderFiles::Demo { .. } => {
            let path = files.local_page(index, position).ok().flatten()?;
            let meta = std::fs::metadata(&path).ok()?;
            Some(SourceStamp::Demo {
                path,
                len: meta.len(),
                modified: meta.modified().ok(),
            })
        }
    }
}

fn source_stamp_valid(
    stamp: &SourceStamp,
    files: &ReaderFiles,
    index: &ImageIndex,
    position: usize,
) -> bool {
    match (stamp, files) {
        (SourceStamp::Account { receipt_generation }, ReaderFiles::Account(_)) => {
            crate::store::page_receipt_generation() == *receipt_generation
        }
        (SourceStamp::Demo { path, len, modified }, ReaderFiles::Demo { .. }) => {
            let Ok(Some(current_path)) = files.local_page(index, position) else { return false; };
            if current_path != *path { return false; }
            let Ok(meta) = std::fs::metadata(path) else { return false; };
            meta.len() == *len && meta.modified().ok() == *modified
        }
        _ => false,
    }
}

enum PreparedOutcome { Ready(PreparedFrame), Missing(Vec<usize>), Cancelled, Failed }
struct PreparedReader {
    core: ReaderCore,
    outcome: PreparedOutcome,
    presented_proof: Option<(crate::image_integrity::ValidatedImage, crate::reader::SourcePreparation, Option<SourceStamp>)>,
}

/// A pre-render input, distinct from the focus written back by rendering.
/// In particular, rotated pages can acquire different source coordinates.
#[derive(Clone, PartialEq)]
struct FrameInput {
    anchor: ReadingAnchor,
    crop_index: usize,
    crop_count: usize,
    settings: ReaderSettings,
    raster_version: u32,
    dither_identity: &'static str,
}

impl FrameInput {
    fn new(core: &ReaderCore) -> Self {
        Self { anchor: core.anchor(0), crop_index: core.crop_index(),
            crop_count: core.crop_count(), settings: core.settings().clone(),
            raster_version: READER_RASTER_VERSION, dither_identity: reader_dither_identity(core.settings()) }
    }

    fn matches(&self, core: &ReaderCore) -> bool {
        self.anchor == core.anchor(0) && self.crop_index == core.crop_index()
            && self.crop_count == core.crop_count() && self.settings == *core.settings()
            && self.raster_version == READER_RASTER_VERSION
            && self.dither_identity == reader_dither_identity(core.settings())
    }

    fn allocated_bytes(&self) -> u64 {
        (self.anchor.episode_id.capacity() + self.anchor.revision.capacity()
            + self.anchor.page_id.capacity()) as u64
    }
}

#[derive(Clone, PartialEq)]
struct NextFrameKey {
    epoch: u64,
    generation: u64,
    origin_version: u64,
    origin: FrameInput,
    target: FrameInput,
    viewport: Viewport,
    landscape: bool,
}

impl NextFrameKey {
    fn origin_is_current(&self, state: &ReadingState, epoch: u64,
        viewport: Viewport, landscape: bool,
    ) -> bool {
        self.epoch == epoch && self.generation == state.generation
            && self.origin_version == state.version && self.viewport == viewport
            && self.landscape == landscape && !state.demo_strip
            && !state.loading && !state.rendering && state.queued.is_empty()
            && state.error.is_none() && !state.cancelled.load(Ordering::Acquire)
            && state.presented_core.as_ref().is_some_and(|core| self.origin.matches(core))
            && state.core.as_ref().is_some_and(|core| self.origin.matches(core))
    }

    fn target_is_current(&self, state: &ReadingState, epoch: u64,
        viewport: Viewport, landscape: bool,
    ) -> bool {
        self.epoch == epoch && self.generation == state.generation
            && state.version == self.origin_version.wrapping_add(1)
            && self.viewport == viewport && self.landscape == landscape
            && !state.demo_strip && !state.cancelled.load(Ordering::Acquire)
            && state.presented_core.as_ref().is_some_and(|core| self.origin.matches(core))
            && state.core.as_ref().is_some_and(|core| self.target.matches(core))
    }

    fn allocated_bytes(&self) -> u64 {
        self.origin.allocated_bytes().saturating_add(self.target.allocated_bytes())
    }

    fn source_notified(&self, event: &DownloadEvent) -> bool {
        match &event.kind {
            DownloadEventKind::PageReady { episode_id, revision, page_id, page_index, .. } =>
                episode_id == &self.target.anchor.episode_id && revision == &self.target.anchor.revision
                    && page_id == &self.target.anchor.page_id && *page_index == self.target.anchor.page_index,
            DownloadEventKind::IndexReady { index } => index.episode_id == self.target.anchor.episode_id,
            _ => false,
        }
    }
}

struct NextFrame {
    key: NextFrameKey,
    core: ReaderCore,
    frame: PreparedFrame,
    proof: crate::image_integrity::ValidatedImage,
    preparation: crate::reader::SourcePreparation,
    source_stamp: Option<SourceStamp>,
}

impl NextFrame {
    fn retained_bytes(&self) -> u64 {
        self.metadata_bytes().saturating_add(self.frame.pixel_bytes())
    }

    fn metadata_bytes(&self) -> u64 {
        next_frame_metadata_bytes(&self.key, &self.core, &self.proof)
    }
}

fn next_frame_metadata_bytes(key: &NextFrameKey, core: &ReaderCore,
    proof: &crate::image_integrity::ValidatedImage) -> u64
{
    (std::mem::size_of::<NextFrame>() as u64).saturating_add(key.allocated_bytes())
        .saturating_add(core.retained_preparation_metadata_bytes())
        .saturating_add(proof.sha256.capacity() as u64)
}

/// A rendered single-page frame cached for multi-page lookahead (`N+2`, `N+3`)
/// or instant backward turning (`N-1`), sharing the same `NEXT_FRAME_BYTES`
/// ceiling and requiring the exact same fresh source/receipt verification on reuse.
struct CachedPreparedFrame {
    epoch: u64,
    generation: u64,
    target: FrameInput,
    viewport: Viewport,
    landscape: bool,
    core: ReaderCore,
    frame: PreparedFrame,
    proof: crate::image_integrity::ValidatedImage,
    preparation: crate::reader::SourcePreparation,
    source_stamp: Option<SourceStamp>,
}

impl CachedPreparedFrame {
    fn retained_bytes(&self) -> u64 {
        (std::mem::size_of::<Self>() as u64)
            .saturating_add(self.target.allocated_bytes())
            .saturating_add(self.core.retained_preparation_metadata_bytes())
            .saturating_add(self.proof.sha256.capacity() as u64)
            .saturating_add(self.frame.pixel_bytes())
    }

    fn matches_target(&self, state: &ReadingState, epoch: u64, core: &ReaderCore,
        viewport: Viewport, landscape: bool,
    ) -> bool {
        if self.epoch != epoch || self.generation != state.generation
            || self.viewport != viewport || self.landscape != landscape
            || state.demo_strip || state.cancelled.load(Ordering::Acquire)
        {
            return false;
        }
        if self.target.matches(core) {
            return true;
        }
        // In whole-page Page mode at unit zoom, stepping backward (`step(false)`)
        // before a page's layout is cached leaves `source_y = 1.0` as a sentinel
        // even though the single viewport renders identically to `source_y = 0.0`.
        let anchor = core.anchor(0);
        self.target.settings.mode == DisplayMode::Page
            && self.target.settings.zoom_ratio == 1.0
            && self.target.crop_index == 0
            && self.target.crop_count == 1
            && core.crop_index() == 0
            && core.crop_count() == 1
            && self.target.settings == *core.settings()
            && self.target.raster_version == READER_RASTER_VERSION
            && self.target.dither_identity == reader_dither_identity(core.settings())
            && self.target.anchor.episode_id == anchor.episode_id
            && self.target.anchor.revision == anchor.revision
            && self.target.anchor.page_id == anchor.page_id
            && self.target.anchor.page_index == anchor.page_index
            && self.target.anchor.zoom_ratio == anchor.zoom_ratio
            && self.target.anchor.rotation == anchor.rotation
            && self.target.anchor.mode == anchor.mode
    }

    fn source_notified(&self, event: &DownloadEvent) -> bool {
        match &event.kind {
            DownloadEventKind::PageReady { episode_id, revision, page_id, page_index, .. } =>
                episode_id == &self.target.anchor.episode_id && revision == &self.target.anchor.revision
                    && page_id == &self.target.anchor.page_id && *page_index == self.target.anchor.page_index,
            DownloadEventKind::IndexReady { index } => index.episode_id == self.target.anchor.episode_id,
            _ => false,
        }
    }

    fn into_next_frame(self, key: NextFrameKey) -> NextFrame {
        NextFrame { key, core: self.core, frame: self.frame, proof: self.proof, preparation: self.preparation, source_stamp: self.source_stamp }
    }
}

impl ReadingState {
    fn prepared_cache_bytes(&self) -> u64 {
        self.prepared_cache.iter().fold(0u64, |sum, entry| sum.saturating_add(entry.retained_bytes()))
    }

    fn total_prepared_bytes(&self) -> u64 {
        self.next_frame.retained_bytes()
            .saturating_add(self.ahead_frame.retained_bytes())
            .saturating_add(self.prepared_cache_bytes())
    }

    fn clear_prepared_cache(&mut self) {
        self.ahead_frame.cancel();
        self.ahead_frame_pending = false;
        self.prepared_cache.clear();
    }

    fn cancel_all_predictions(&mut self) {
        self.next_frame.cancel();
        self.next_frame_deferred = false;
        self.clear_prepared_cache();
    }

    fn trim_prepared_cache_to_budget(&mut self, reserved_bytes: u64) {
        while self.prepared_cache_bytes().saturating_add(reserved_bytes) > NEXT_FRAME_BYTES {
            if self.prepared_cache.pop_front().is_none() { break; }
        }
    }

    fn insert_prepared_cache(&mut self, entry: CachedPreparedFrame) {
        self.prepared_cache.retain(|existing| existing.target != entry.target);
        let entry_bytes = entry.retained_bytes();
        let fixed = self.next_frame.retained_bytes().saturating_add(self.ahead_frame.retained_bytes());
        if fixed.saturating_add(entry_bytes) > NEXT_FRAME_BYTES {
            return;
        }
        self.trim_prepared_cache_to_budget(fixed.saturating_add(entry_bytes));
        if self.total_prepared_bytes().saturating_add(entry_bytes) <= NEXT_FRAME_BYTES {
            self.prepared_cache.push_back(entry);
        }
    }

    fn take_prepared_cache(&mut self, epoch: u64, core: &ReaderCore,
        viewport: Viewport, landscape: bool,
    ) -> Option<CachedPreparedFrame> {
        let index = self.prepared_cache.iter().rposition(|entry| {
            entry.matches_target(self, epoch, core, viewport, landscape)
        })?;
        self.prepared_cache.remove(index)
    }

    fn has_cached_target(&self, epoch: u64, core: &ReaderCore, viewport: Viewport, landscape: bool) -> bool {
        self.prepared_cache.iter().any(|entry| entry.matches_target(self, epoch, core, viewport, landscape))
    }
}

enum NextFrameSlot {
    Empty,
    Preparing { key: NextFrameKey, cancelled: Arc<AtomicBool> },
    Ready(Box<NextFrame>),
}

impl NextFrameSlot {
    fn cancel(&mut self) {
        match self {
            Self::Preparing { cancelled, .. } => {
                // This marker remains until the actual worker reports exit.
                cancelled.store(true, Ordering::Release);
            }
            Self::Ready(_) => *self = Self::Empty,
            Self::Empty => {}
        }
    }

    fn take_matching(&mut self, matches: impl FnOnce(&NextFrameKey) -> bool) -> Option<NextFrame> {
        if matches!(self, Self::Preparing { .. }) {
            self.cancel();
            return None;
        }
        match std::mem::replace(self, Self::Empty) {
            Self::Ready(frame) if matches(&frame.key) => Some(*frame),
            _ => None,
        }
    }

    fn retained_bytes(&self) -> u64 {
        match self { Self::Ready(frame) => frame.retained_bytes(), _ => 0 }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Preparing { cancelled, .. } if cancelled.load(Ordering::Acquire) => "cancelling",
            Self::Preparing { .. } => "preparing",
            Self::Ready(_) => "ready",
        }
    }
}

#[derive(Clone)]
enum ReaderFiles {
    Demo { paths: Vec<PathBuf>, strip: Option<PathBuf>, strip_active: bool },
    Account(LocalPageResolver),
}

impl ReaderFiles {
    fn local_page(&self, index: &ImageIndex, position: usize) -> Result<Option<PathBuf>> {
        let Some(page) = index.images.get(position) else { return Ok(None); };
        match self {
            Self::Demo { paths, strip, strip_active } => {
                let path = if *strip_active { strip.clone() } else { paths.get(position).cloned() };
                Ok(path.filter(|path| path.is_file()))
            }
            Self::Account(resolver) => resolver.local_page(&index.episode_id, &index.revision, &page.id),
        }
    }

    fn source(&self, index: &ImageIndex, position: usize,
        previous: Option<&crate::image_integrity::ValidatedImage>, cancelled: &AtomicBool,
    ) -> Result<Option<Option<crate::reader::ValidatedGraySource>>> {
        self.source_profiled(index, position, previous, cancelled, None)
    }

    fn source_profiled(&self, index: &ImageIndex, position: usize,
        previous: Option<&crate::image_integrity::ValidatedImage>, cancelled: &AtomicBool,
        profile: Option<&mut crate::reader::ReaderPreparationProfile>,
    ) -> Result<Option<Option<crate::reader::ValidatedGraySource>>> {
        let Some(page) = index.images.get(position) else { return Ok(None); };
        match (self, profile) {
            (Self::Demo { .. }, Some(profile)) => self.local_page(index, position)?
                .map(|path| crate::reader::load_changed_source_profiled(&path, previous, profile).map_err(anyhow::Error::new))
                .transpose(),
            (Self::Demo { .. }, None) => self.local_page(index, position)?
                .map(|path| crate::reader::load_changed_source(&path, previous).map_err(anyhow::Error::new))
                .transpose(),
            (Self::Account(resolver), Some(profile)) => {
                let before = profile.unchanged_sources;
                let result = resolver.with_local_page_or_unchanged_profiled(
                    &index.episode_id, &index.revision, &page.id, previous, cancelled, profile,
                    |profile| &mut profile.stages,
                    |receipt, profile| crate::reader::lookup_cached_receipt_source(receipt, Some(profile)),
                    |receipt, encoded, profile| crate::reader::decode_receipt_source_profiled(
                        receipt, encoded, cancelled, Some(profile)))?;
                if matches!(result, Some(None)) && profile.unchanged_sources == before {
                    profile.unchanged_sources = profile.unchanged_sources.saturating_add(1);
                }
                Ok(result)
            },
            (Self::Account(resolver), None) => resolver.with_local_page_or_unchanged(
                &index.episode_id, &index.revision, &page.id, previous, cancelled,
                |receipt| crate::reader::lookup_cached_receipt_source(receipt, None),
                |receipt, encoded| crate::reader::decode_receipt_source_profiled(receipt, encoded, cancelled, None)),
        }
    }

    fn prepared_source_profiled(&self, index: &ImageIndex, position: usize,
        previous: Option<&crate::image_integrity::ValidatedImage>, preparation: crate::reader::SourcePreparation,
        cancelled: &AtomicBool, profile: Option<&mut crate::reader::ReaderPreparationProfile>,
    ) -> Result<Option<Option<crate::reader::PreparedGraySource>>> {
        let Some(page) = index.images.get(position) else { return Ok(None); };
        match (self, profile) {
            (Self::Demo { .. }, profile) => self.local_page(index, position)?
                .map(|path| crate::reader::prepare_changed_source(&path, previous, preparation, cancelled, profile)
                    .map_err(anyhow::Error::new)).transpose(),
            (Self::Account(resolver), Some(profile)) => {
                let before = profile.unchanged_sources;
                let result = resolver.with_local_page_or_unchanged_profiled(
                    &index.episode_id, &index.revision, &page.id, previous, cancelled, profile,
                    |profile| &mut profile.stages,
                    |receipt, profile| crate::reader::lookup_cached_receipt_source(receipt, Some(profile))
                        .map(crate::reader::PreparedGraySource::Original),
                    |receipt, encoded, profile| crate::reader::decode_receipt_source_profiled(
                        receipt, encoded, cancelled, Some(profile))
                        .map(|opt| opt.map(|(proof, source)| (proof, crate::reader::PreparedGraySource::Original(source)))))?;
                if matches!(result, Some(None)) && profile.unchanged_sources == before {
                    profile.unchanged_sources = profile.unchanged_sources.saturating_add(1);
                }
                Ok(result)
            },
            (Self::Account(resolver), None) => resolver.with_local_page_or_unchanged(
                &index.episode_id, &index.revision, &page.id, previous, cancelled,
                |receipt| crate::reader::lookup_cached_receipt_source(receipt, None)
                    .map(crate::reader::PreparedGraySource::Original),
                |receipt, encoded| crate::reader::decode_receipt_source_profiled(receipt, encoded, cancelled, None)
                    .map(|opt| opt.map(|(proof, source)| (proof, crate::reader::PreparedGraySource::Original(source))))),
        }
    }
}

struct PreparedThumbnail {
    page: usize,
    raster: Option<Arc<Raster>>,
    proof: Option<crate::image_integrity::ValidatedImage>,
    unchanged: bool,
    failed: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct ThumbnailPlan {
    revision: String,
    start: usize,
    end: usize,
    size: (u32, u32),
    dither: bool,
    hardware_dither: bool,
    spatial_dither: Option<SpatialDither>,
    raster_version: u32,
}

impl App {
    pub(super) fn active_reader_identity(&self) -> Option<(&str, &str)> {
        self.reading.as_ref().map(|state| (state.comic_id.as_str(), state.episode_id.as_str()))
    }

    pub(super) fn reader_blocks_optional_cover_work(&self) -> bool {
        self.reading.as_ref().is_some_and(|state| state.loading || state.rendering || state.render_again
            || state.render_after_sleep || !state.queued.is_empty()
            || matches!(state.next_frame, NextFrameSlot::Preparing { .. }) || state.thumbnails_rendering
            || state.next_frame_retry_pending || state.next_frame_waiting_for_idle
            || state.next_frame_deferred)
    }

    pub fn reader_has_presented_page(&self) -> bool {
        self.reading.as_ref().is_some_and(ReadingState::has_presented_page)
    }

    pub(super) fn direct_reader_frame_active(&self) -> bool {
        self.direct_reader_frame_eligible().is_some()
    }

    fn reader_render_viewport(&self, settings: &ReaderSettings) -> Viewport {
        if let Some(ui) = self.ui.upgrade() {
            let size = ui.window().size();
            let scale = ui.window().scale_factor();
            if size.width > 0 && size.height > 0 && scale.is_finite() && scale > 0.0 {
                let columns = if self.options.landscape && settings.landscape_spread
                    && settings.mode == DisplayMode::Page && settings.fit == FitMode::Page { 2.0 } else { 1.0 };
                return Viewport { width: (size.width as f32 / columns).round().max(1.0) as u32,
                    height: size.height, scale_factor: scale };
            }
        }
        reader_viewport(self.platform.logical_viewport_size(), self.options.landscape,
            settings, self.platform.scale_factor())
    }

    pub(super) fn reconcile_reader_viewport(&mut self) -> Result<()> {
        if self.route != "reader" || self.is_suspended() || self.sleep_screen.active { return Ok(()); }
        let Some(viewport) = self.reading.as_ref().and_then(|state| state.core.as_ref())
            .map(|core| self.reader_render_viewport(core.settings())) else { return Ok(()); };
        let changed = self.reading.as_ref().is_some_and(|state|
            state.requested_viewport.is_some_and(|requested| requested != viewport));
        if !changed { return Ok(()); }
        if let Some(state) = self.reading.as_mut() {
            state.requested_viewport = Some(viewport);
            state.version = state.version.wrapping_add(1);
            state.cancel_all_predictions();
            state.error = None;
            state.render_again = true;
        }
        self.view_dirty.mark(super::View::Reader);
        self.request_reader_render()
    }

    fn presented_reader_refresh_scene(&self) -> ReaderRefreshScene {
        if self.route != "reader" || self.sleep_screen.active || self.is_suspended() {
            return ReaderRefreshScene::Normal;
        }
        let scene = self.reading.as_ref().map_or(ReaderRefreshScene::Normal, ReadingState::refresh_scene);
        let visible_global_overlay = self.ui.upgrade().map(|ui|
            ui.global::<AuthModel>().get_net_visible() || !ui.global::<ShellModel>().get_toast().is_empty());
        let global_overlay = reader_global_overlay_visible(visible_global_overlay, self.pending_network.is_some(),
            self.toast_until.is_some_and(|until| until > Instant::now()));
        if scene == ReaderRefreshScene::FastContent && global_overlay { ReaderRefreshScene::FastOverlay }
        else { scene }
    }

    fn direct_reader_frame_eligible(&self) -> Option<DirectReaderFrame> {
        if !self.platform.supports_direct_reader_frame()
            || self.route != "reader"
            || self.sleep_screen.active
            || self.is_suspended()
            || self.options.landscape
        {
            return None;
        }
        let state = self.reading.as_ref()?;
        let core = state.presented_core.as_ref()?;
        if core.is_spread() || state.presented_strip || !state.unobstructed_content_scene() {
            return None;
        }
        let visible_global_overlay = self.ui.upgrade().map(|ui|
            ui.global::<AuthModel>().get_net_visible() || !ui.global::<ShellModel>().get_toast().is_empty());
        if reader_global_overlay_visible(visible_global_overlay, self.pending_network.is_some(),
            self.toast_until.is_some_and(|until| until > Instant::now()))
        {
            return None;
        }
        let raster = state.page_raster.as_ref()?;
        let luma = raster.pixels.luma_arc()?;
        Some(DirectReaderFrame { width: raster.width, height: raster.height, luma })
    }

    /// Keep processing attached to the pixels on screen, including retained
    /// frames while another setting or page is being prepared in a worker.
    pub(super) fn sync_presented_reader_dithering(&mut self) {
        let direct_frame = self.direct_reader_frame_eligible();
        if direct_frame.is_none() {
            // Materialize the lazy RGB8 Slint image before clearing direct-gray
            // bypass so any overlay, menu, toast, or rotation change composites
            // over the exact currently presented page.
            let mut needs_view_refresh = false;
            let materialized = self.reading.as_mut().and_then(|state| {
                if state.reader_view_deferred {
                    state.reader_view_deferred = false;
                    needs_view_refresh = true;
                }
                if state.page.size().width == 0 {
                    state.page_raster.as_ref().map(|raster| {
                        state.page = raster.pixels.image();
                        state.page.clone()
                    })
                } else {
                    None
                }
            });
            if let Some(image) = materialized {
                if let Some(ui) = self.ui.upgrade() {
                    ui.global::<ReaderModel>().set_page(image);
                }
                needs_view_refresh = true;
            }
            if needs_view_refresh {
                self.view_dirty.mark(super::View::Reader);
            }
        }
        self.platform.set_direct_reader_frame(direct_frame);
        let scene = self.presented_reader_refresh_scene();
        let scene_changed = self.platform.reader_refresh_scene() != scene;
        // Publish the visible scene before changing the retained input format.
        // A pending preference never qualifies old Gray8 pixels for DU.
        self.platform.set_reader_refresh_scene(scene);
        let enabled = self.route == "reader" && !self.sleep_screen.active
            && self.reading.as_ref().and_then(ReadingState::displayed_dither_settings)
                .is_some_and(ReaderSettings::uses_hardware_dither);
        let changed = self.platform.reader_hardware_y4_requested() != enabled;
        if changed {
            // A failed hardware path retains this intent until software pixels
            // are installed, allowing safe processing of the old Gray8 frame.
            self.platform.set_reader_hardware_y4(enabled);
        }
        // Expiry and preparation feedback can change the visible scene without
        // an input event; publish that change before the same tick renders it.
        if (changed || scene_changed) && self.route == "reader" { self.view_dirty.mark(super::View::Reader); }
        if self.is_suspended() || self.sleep_screen.active { return; }
        if changed || scene_changed {
            if let Some(ui) = self.ui.upgrade() { ui.window().request_redraw(); }
            match scene {
                ReaderRefreshScene::FastContent => { let _ = self.platform.request_refresh(RefreshReason::ReaderGeometry); }
                ReaderRefreshScene::FastOverlay => { let _ = self.platform.submit_refresh(RefreshPlan { kind: RefreshKind::Ui, rect: None }); }
                ReaderRefreshScene::Normal => { let _ = self.platform.submit_refresh(RefreshPlan { kind: RefreshKind::Full, rect: None }); }
            }
        }
        let thumbnails_changed = self.route == "reader" && self.reading.as_ref().is_some_and(|state| {
            let expected = state.thumbnail_dithering();
            state.sheet == "grid" && state.thumbnail_plan.as_ref()
                .is_some_and(|plan| (plan.dither, plan.hardware_dither, plan.spatial_dither) != expected
                    || plan.raster_version != READER_RASTER_VERSION)
        });
        if thumbnails_changed {
            if let Err(error) = self.request_reader_thumbnails() {
                eprintln!("bilicomics: reader dithering thumbnail refresh failed: {error:#}");
            }
        }
    }

    /// Rebuild the target after a rejected hardware request without changing
    /// the retained image's processing intent before its replacement arrives.
    pub(super) fn reconcile_reader_dithering(&mut self) -> Result<()> {
        self.sync_presented_reader_dithering();
        if self.route != "reader" || self.sleep_screen.active { return Ok(()); }
        let available = self.platform.hardware_y4_available();
        let changed = if let Some(state) = self.reading.as_mut() {
            let hardware_dither = reader_hardware_dither(&state.saved, available);
            let spatial_dither = Some(selected_spatial_dither(state.saved.dither, &state.saved.dither_method));
            if let Some(core) = state.core.as_mut().filter(|core|
                core.settings().hardware_dither != hardware_dither || core.settings().spatial_dither != spatial_dither
                    || core.settings().dither != state.saved.dither) {
                let mut settings = core.settings().clone();
                settings.dither = state.saved.dither;
                settings.spatial_dither = spatial_dither;
                settings.hardware_dither = hardware_dither;
                core.update_settings(settings)?;
                state.cancel_all_predictions();
                state.version = state.version.wrapping_add(1);
                true
            } else { false }
        } else { false };
        if changed {
            self.view_dirty.mark(super::View::Reader);
            self.request_reader_render()?;
        }
        Ok(())
    }

    pub(super) fn current_sleep_comic(&self) -> Option<crate::domain::Comic> {
        if self.route != "reader" { return None; }
        let state = self.reading.as_ref().filter(|state| !state.cancelled.load(Ordering::Acquire))?;
        state.detail.as_ref().map(|detail| &detail.comic)
            .filter(|comic| comic.id == state.comic_id)
            .or_else(|| self.catalog.detail.as_ref().map(|detail| &detail.comic)
                .filter(|comic| comic.id == state.comic_id))
            .or_else(|| self.catalog.comics.iter().find(|comic| comic.id == state.comic_id))
            .cloned()
    }

    pub(super) fn initialize_demo_anchor(&mut self) -> Result<()> {
        let Some(demo) = self.demo.as_ref() else { return Ok(()); };
        let resume_comic = demo.fixture["continue_reading"]["comic_id"].as_u64().map(|id| id.to_string());
        for comic in demo.comics.iter().filter(|comic| resume_comic.as_deref() == Some(comic.id.as_str())) {
            if self.store.load_anchor(&self.account, &comic.id)?.is_some() { continue; }
            let Some(episode_id) = comic.last_episode_id.as_ref() else { continue; };
            let Some(index) = demo.indices.iter().find(|index| &index.episode_id == episode_id) else { continue; };
            if index.images.is_empty() { continue; }
            let page = comic.extra["read_page"].as_u64().unwrap_or(1).saturating_sub(1) as usize;
            let mut core = ReaderCore::new(index.clone(), ReaderSettings::default())?;
            core.set_page(page.min(index.images.len() - 1))?;
            self.store.save_anchor(&self.account, &comic.id, &core.anchor(now()))?;
        }
        Ok(())
    }

    pub(super) fn open_reader_for_comic(&mut self, comic_id: &str) -> Result<()> {
        let detail = self.reader_cached_detail(comic_id)?;
        let Some(detail) = detail else { return self.request_reader_detail(comic_id, None); };
        let anchor = self.store.load_anchor(&self.account, comic_id)?;
        let selected = anchor.as_ref().and_then(|anchor| detail.episodes.iter().find(|episode| episode.id == anchor.episode_id))
            .or_else(|| detail.comic.last_episode_id.as_ref().and_then(|id| detail.episodes.iter().find(|episode| &episode.id == id)))
            .or_else(|| detail.episodes.iter().find(|episode| episode.readable_at(now())))
            .or_else(|| detail.episodes.first()).map(|episode| episode.id.clone());
        if let Some(episode_id) = selected { self.open_episode(comic_id, &episode_id)?; }
        else { self.toast("common_empty"); }
        Ok(())
    }

    pub(super) fn open_episode(&mut self, comic_id: &str, episode_id: &str) -> Result<()> {
        self.open_episode_at(comic_id, episode_id, None, false)
    }

    pub(super) fn open_episode_from_start(&mut self, comic_id: &str, episode_id: &str) -> Result<()> {
        self.open_episode_at(comic_id, episode_id, None, true)
    }

    pub(super) fn open_offline_episode(&mut self, comic_id: &str, episode_id: &str, revision: &str) -> Result<()> {
        self.open_episode_at(comic_id, episode_id, Some(revision), false)
    }

    fn open_episode_at(&mut self, comic_id: &str, episode_id: &str, retained_revision: Option<&str>, from_start: bool) -> Result<()> {
        self.defer_sleep_cover_for_reader_activity();
        let Some(detail) = self.reader_cached_detail(comic_id)? else {
            if retained_revision.is_some() { self.toast("common_no_download"); return Ok(()); }
            return self.request_reader_detail(comic_id, Some(episode_id));
        };
        let Some(episode) = detail.episodes.iter().find(|episode| episode.id == episode_id).cloned() else {
            if retained_revision.is_some() { self.toast("common_no_download"); return Ok(()); }
            return self.request_reader_detail(comic_id, Some(episode_id));
        };
        if !episode.readable_at(now()) {
            if retained_revision.is_none() && episode.access == EpisodeAccess::Locked { self.catalog.detail = Some(detail); self.open_purchase(episode_id)?; }
            else { self.toast(reader_blocked_message(&episode, now())); }
            return Ok(());
        }
        let mut anchor = self.store.load_anchor(&self.account, comic_id)?.filter(|anchor| anchor.episode_id == episode_id);
        let cached = if let Some(revision) = retained_revision {
            let cached = self.store.load_index(&self.account, episode_id, Some(revision))?;
            if cached.as_ref().is_none_or(|index| index.images.is_empty()) {
                self.toast("common_no_download");
                return Ok(());
            }
            cached
        } else if let Some(anchor) = anchor.as_ref() {
            self.store.load_index(&self.account, episode_id, Some(&anchor.revision))?
                .or(self.store.load_index(&self.account, episode_id, None)?)
        } else { self.store.load_index(&self.account, episode_id, None)? };
        if anchor.is_none() && self.demo.is_some() && detail.comic.last_episode_id.as_deref() == Some(episode_id) {
            if let Some(index) = cached.as_ref() {
                if let Some(page) = detail.comic.extra["read_page"].as_u64().filter(|page| *page > 0) {
                    let mut core = ReaderCore::new(index.clone(), ReaderSettings::default())?;
                    core.set_page((page.saturating_sub(1) as usize).min(core.page_count() - 1))?;
                    anchor = Some(core.anchor(now()));
                }
            }
        }
        if cached.is_none() && self.demo.is_none()
            && (!self.require_network("reader", "open-episode", &format!("{comic_id}:{episode_id}")) || !self.require_session()) {
            return Ok(());
        }
        if from_start { anchor = None; }
        let generation = self.begin_reader(comic_id, episode_id)?;
        if let Some(state) = self.reading.as_mut() { state.detail = Some(detail.clone()); }
        self.catalog.detail = Some(detail);
        if let Some(index) = cached {
            self.install_reader_index(generation, index, anchor)?;
        } else if let Some(demo) = self.demo.as_ref() {
            if let Some(index) = demo.indices.iter().find(|index| index.episode_id == episode_id).cloned() {
                self.install_reader_index(generation, index, anchor)?;
            } else { self.fail_reader("common_no_download"); }
        } else {
            let client = self.client.clone();
            let id = episode_id.to_owned();
            self.source_job("reader-index", async move { client.image_index(&id).await }, move |app, result| {
                if !app.reader_is_current(generation) { return; }
                match result {
                    Ok(index) => {
                        if let Err(error) = app.store.save_index(&app.account, &index)
                            .and_then(|_| app.install_reader_index(generation, index, anchor)) {
                            eprintln!("bilicomics: reader index persistence failed: {error:#}");
                            app.fail_reader("common_storage_error");
                        }
                    }
                    Err(error) => { app.source_failure(&error); app.fail_reader(reader_source_message(error.kind)); }
                }
            });
        }
        Ok(())
    }

    pub(super) fn reader_cached_detail(&self, comic_id: &str) -> Result<Option<ComicDetail>> {
        Ok(self.catalog.detail.as_ref().filter(|detail| detail.comic.id == comic_id).cloned()
            .or(self.store.load_detail(&self.account, comic_id)?))
    }

    fn request_reader_detail(&mut self, comic_id: &str, episode_id: Option<&str>) -> Result<()> {
        let value = episode_id.map_or_else(|| comic_id.to_owned(), |id| format!("{comic_id}:{id}"));
        if !self.require_network("reader", if episode_id.is_some() { "open-episode" } else { "open-comic" }, &value)
            || !self.require_session() { return Ok(()); }
        let generation = self.begin_reader(comic_id, episode_id.unwrap_or_default())?;
        let id = comic_id.to_owned();
        let target = episode_id.map(str::to_owned);
        let client = self.client.clone();
        self.source_job("reader-detail", async move { client.comic_detail(&id).await }, move |app, result| {
            if !app.reader_is_current(generation) || app.route != "reader" { return; }
            match result {
                Ok(detail) => {
                    if target.as_ref().is_some_and(|id| !detail.episodes.iter().any(|episode| &episode.id == id)) {
                        app.fail_reader("common_source_error");
                        return;
                    }
                    let comic_id = detail.comic.id.clone();
                    if let Err(error) = app.store.save_detail(&app.account, &detail) {
                        eprintln!("bilicomics: reader catalog persistence failed: {error:#}");
                        app.fail_reader("common_storage_error");
                        return;
                    }
                    app.catalog.detail = Some(detail);
                    let opened = if let Some(episode_id) = target { app.open_episode(&comic_id, &episode_id) }
                        else { app.open_reader_for_comic(&comic_id) };
                    if let Err(error) = opened {
                        eprintln!("bilicomics: reader catalog application failed: {error:#}");
                        app.fail_reader("common_source_error");
                    }
                }
                Err(error) => { app.source_failure(&error); app.fail_reader(reader_source_message(error.kind)); }
            }
        });
        Ok(())
    }

    fn begin_reader(&mut self, comic_id: &str, episode_id: &str) -> Result<u64> {
        if self.route == "purchase" && self.reading.is_none() {
            self.reader_origin = "detail".into();
        } else if matches!(self.route.as_str(), "shelf" | "store" | "search" | "detail" | "downloads") {
            self.reader_origin.clone_from(&self.route);
        }
        self.save_reading_position()?;
        if let Err(error) = self.release_reader() {
            eprintln!("bilicomics: previous reader retirement warning: {error:#}");
            self.toast("common_storage_error");
        }
        self.reading = None;
        self.sequence = self.sequence.checked_add(1).context("Reader generation sequence is exhausted")?;
        let generation = self.sequence;
        let saved = self.store.preference(&self.account, &format!("reader_preferences_{comic_id}"))?
            .unwrap_or_else(|| SavedReaderPreferences::from(&self.preferences));
        self.reading = Some(ReadingState::pending(comic_id.to_owned(), episode_id.to_owned(), generation, saved,
            !self.preferences.reader_guidance_seen, self.demo.is_some()));
        self.navigate("reader");
        Ok(generation)
    }

    fn release_reader(&mut self) -> Result<()> {
        self.platform.set_direct_reader_frame(None);
        self.platform.set_reader_performance_operation(None);
        self.platform.set_reader_refresh_scene(ReaderRefreshScene::Normal);
        self.platform.set_reader_hardware_y4(false);
        let mut released = Ok(());
        if let Some(state) = self.reading.as_mut() {
            state.page_raster = None;
            state.presented_proof = None;
            state.cancelled.store(true, Ordering::Release);
            state.render_cancelled.store(true, Ordering::Release);
            state.thumbnail_cancelled.store(true, Ordering::Release);
            state.cancel_all_predictions();
            if let Some(manager) = self.downloads.as_mut() { released = manager.cancel_reader(state.generation); }
        }
        crate::reader::resources::clear_pixel_buffer_pool();
        for key in ["reader-render", "reader-prepare-next", "reader-prepare-ahead", "reader-thumbnails", "reader-index", "reader-detail", "reader-light-read", "reader-light-write"] { self.invalidate(key); }
        released
    }

    pub(super) fn close_reader(&mut self) -> Result<()> {
        let saved = self.save_reading_position();
        let released = self.release_reader();
        self.reading = None;
        if let Some(ui) = self.ui.upgrade() {
            let view = ui.global::<ReaderModel>();
            view.set_page(slint::Image::default());
            view.set_second_page(slint::Image::default());
            view.set_overview_image(slint::Image::default());
            view.set_thumbnails(ModelRc::default());
            view.set_chapters(ModelRc::default());
            view.set_catalog_chapters(ModelRc::default());
            view.set_thumbnails_loading(false);
            view.set_spread_active(false);
            view.set_retain_page(false);
            view.set_preparing_feedback(false);
            view.set_loading(false);
        }
        if let Err(error) = saved.and(released) {
            // The checkpoint writer retains only the dirty anchor for retry.
            // A failed disk write must not keep an invisible live reader alive.
            eprintln!("bilicomics: reader close checkpoint warning: {error:#}");
            self.toast("common_storage_error");
        }
        Ok(())
    }

    pub(super) fn sync_reader_lease(&mut self) -> Result<()> {
        let current = self.reading.as_ref().filter(|state| self.route == "reader" && !state.cancelled.load(Ordering::Acquire))
            .and_then(|state| state.original_index.as_ref().map(|index|
                (state.generation, state.episode_id.clone(), index.revision.clone())));
        let resolver = self.downloads.as_ref().map(|manager| manager.page_resolver());
        if let Some(manager) = self.downloads.as_mut() { manager.synchronize_reader_owner(current.clone())?; }
        if let Some(state) = self.reading.as_mut() {
            if resolver.is_some() { state.page_resolver = resolver; }
        }
        if current.is_some() && self.downloads.is_some() && !self.is_suspended() && !self.sleep_download_resume_pending() {
            self.enqueue_reader_prefetch(false)?;
            self.reader_page_ready()?;
        }
        Ok(())
    }

    fn reader_is_current(&self, generation: u64) -> bool {
        self.reading.as_ref().is_some_and(|state| state.generation == generation && !state.cancelled.load(Ordering::Acquire))
    }

    fn install_reader_index(&mut self, generation: u64, index: ImageIndex, anchor: Option<ReadingAnchor>) -> Result<()> {
        if !self.reader_is_current(generation) { return Ok(()); }
        if let Some(state) = self.reading.as_mut() { state.cancel_all_predictions(); }
        if let Some(previous) = anchor.as_ref().filter(|anchor| anchor.revision != index.revision) {
            if let Some(state) = self.reading.as_mut() {
                state.pending_index = Some(index);
                state.paged_anchor = Some(previous.clone());
                state.loading = false;
                state.error = Some(i18n::text("read_version_changed"));
            }
            return Ok(());
        }
        let state = self.reading.as_mut().context("Reader state disappeared")?;
        let mut core = ReaderCore::new(index.clone(), reader_settings_for_display(&state.saved,
            self.options.landscape, self.platform.logical_viewport_size(), self.platform.hardware_y4_available()))?;
        if let Some(anchor) = anchor.as_ref() {
            if core.restore(anchor).is_err() {
                state.pending_index = Some(index);
                state.paged_anchor = Some(anchor.clone());
                state.loading = false;
                state.error = Some(i18n::text("read_version_changed"));
                return Ok(());
            }
        }
        core.update_settings(reader_settings_for_display(&state.saved, self.options.landscape,
            self.platform.logical_viewport_size(), self.platform.hardware_y4_available()))?;
        core.set_landscape(self.options.landscape);
        attach_demo_panels(&mut core, self.demo.as_deref())?;
        state.paged_anchor = anchor;
        state.original_index = Some(index.clone());
        state.page_resolver = self.downloads.as_ref().map(|manager| manager.page_resolver());
        state.pending_index = None;
        state.core = Some(core);
        state.loading = true;
        state.error = None;
        if state.saved.mode == "strip" && self.demo.as_ref().is_some_and(|demo| demo.strip.is_some()) {
            self.switch_demo_strip(true)?;
        }
        if let Some(manager) = self.downloads.as_ref() { manager.pin_reader(generation, &index.episode_id, &index.revision)?; }
        self.configure_reader_refresh()?;
        self.request_reader_render()?;
        Ok(())
    }

    fn fail_reader(&mut self, key: &str) {
        self.platform.set_reader_performance_operation(None);
        if let Some(state) = self.reading.as_mut() {
            state.cancel_all_predictions(); state.loading = false; state.error = Some(i18n::text(key));
        }
        self.sync_presented_reader_dithering();
        self.dirty = true;
    }

    pub(super) fn reader_action(&mut self, action: &str, value: &str) -> Result<()> {
        let trace = matches!(action, "turn" | "page" | "source-page" | "seek" | "beginning" | "last-view")
            .then(|| Operation::new("reader")).flatten();
        if let Some(trace) = trace {
            // Only the allowlisted action category is recorded, never its value.
            trace.record("navigation_request", &serde_json::json!({"action": action}));
        }
        self.reader_action_traced(action, value, trace)
    }

    pub(super) fn chapter_page_capacity(&self) -> usize {
        let (mut width, mut height) = self.platform.logical_viewport_size();
        if self.options.landscape { std::mem::swap(&mut width, &mut height); }
        if let Some(ui) = self.ui.upgrade() {
            let size = ui.window().size();
            let scale = ui.window().scale_factor().max(0.1);
            if size.width > 0 && size.height > 0 {
                width = (size.width as f32 / scale).round() as u32;
                height = (size.height as f32 / scale).round() as u32;
            }
        }
        chapter_capacity((width, height), self.is_scribe(), self.detail_selection_active())
    }

    pub(super) fn reader_directory_open(&self) -> bool {
        self.route == "reader" && self.reading.as_ref().is_some_and(|state| state.sheet == "toc")
    }

    pub(super) fn reader_directory_context(&self) -> Option<(&str, usize, &str, bool)> {
        let state = self.reading.as_ref().filter(|_| self.reader_directory_open())?;
        Some((&state.episode_id, state.directory.page, &state.directory.filter, state.directory.descending))
    }

    pub(super) fn restore_reader_directory_catalog(&mut self) -> Result<()> {
        let Some(state) = self.reading.as_mut().filter(|state| state.sheet == "toc") else { return Ok(()); };
        if let Some(detail) = self.store.load_detail(&self.account, &state.comic_id)? {
            state.detail = Some(detail.clone());
            self.catalog.detail = Some(detail);
        }
        Ok(())
    }

    fn reader_directory_selection<'a>(&self, state: &'a ReadingState, capacity: usize) -> ChapterDirectorySelection<'a> {
        let episodes = state.detail.as_ref().map(|detail| self.chapter_episodes(detail,
            Some(&state.episode_id), &state.directory.filter, state.directory.descending)).unwrap_or_default();
        let capacity = capacity.clamp(1, 64);
        let pages = episodes.len().div_ceil(capacity).max(1);
        let page = if state.directory.follow_current {
            episodes.iter().position(|episode| episode.id == state.episode_id)
                .map_or(1, |position| position / capacity + 1)
        } else if state.directory.capacity != capacity {
            state.directory.page.saturating_sub(1).saturating_mul(state.directory.capacity) / capacity + 1
        } else { state.directory.page };
        ChapterDirectorySelection { episodes, page: page.clamp(1, pages), pages, capacity }
    }

    fn synchronize_reader_directory(&mut self, capacity: usize) {
        let selection = self.reading.as_ref().map(|state| {
            let selection = self.reader_directory_selection(state, capacity);
            (selection.page, selection.pages, selection.capacity)
        });
        if let (Some(state), Some((page, pages, capacity))) = (self.reading.as_mut(), selection) {
            state.directory.page = page;
            state.directory.pages = pages;
            state.directory.capacity = capacity;
        }
    }

    fn reader_directory_page(&self, state: &ReadingState, capacity: usize) -> Result<ChapterDirectoryPage> {
        let selection = self.reader_directory_selection(state, capacity);
        let mut rows = Vec::new();
        let mut catalog_rows = Vec::new();
        if state.detail.is_some() {
            let position = state.visible_core().map(|core| (core.page_index() + 1, core.page_count()));
            for episode in selection.episodes.iter().skip((selection.page - 1) * selection.capacity).take(selection.capacity) {
                let item = self.episode_view_at(episode, Some(&state.episode_id), position)?;
                let current = episode.id == state.episode_id;
                let progress = if current {
                    state.visible_core().map(|core| match core.settings().mode {
                        DisplayMode::Strip => format!("{} · {}{} / {}{}", i18n::text("read_reading"),
                            i18n::text("read_page_prefix"), core.crop_index() + 1, core.crop_count(), i18n::text("read_screen_suffix")),
                        DisplayMode::Panel => format!("{} · {}", i18n::text("read_reading"), i18n::format("read_panel_progress", &[
                            ("page", (core.page_index() + 1).to_string()), ("total", core.page_count().to_string()),
                            ("panel", (core.crop_index() + 1).to_string())])),
                        DisplayMode::Page => format!("{} {} / {}", i18n::text("read_reading"), core.page_index() + 1, core.page_count()),
                    }).unwrap_or_else(|| item.reading.to_string())
                } else { item.reading.to_string() };
                let tag = if current { i18n::text("read_reading") }
                    else if episode.read { i18n::text("common_read") } else { item.access.to_string() };
                let locked = episode.access == EpisodeAccess::Locked;
                let badge = if locked {
                    item.access.to_string()
                } else if item.downloaded {
                    i18n::text("cat_downloaded")
                } else if current {
                    i18n::text("read_reading")
                } else if !item.readable {
                    item.access.to_string()
                } else {
                    String::new()
                };
                catalog_rows.push(ComicChapterItem {
                    id: item.id.clone(),
                    order: item.order.clone(),
                    title: item.title.clone(),
                    meta: progress.clone().into(),
                    badge: badge.into(),
                    current,
                    read: episode.read || current,
                    downloaded: item.downloaded,
                    locked,
                    // Locked episodes remain tappable so the user can open BiliComics's purchase card.
                    readable: item.readable || locked,
                });
                rows.push(ReaderChapter { id: item.id, order: item.order, title: item.title,
                    tag: tag.into(), progress: progress.into(), access: item.access, storage: item.storage,
                    current, read: episode.read || current, downloaded: item.downloaded,
                    readable: item.readable, temporary: item.temporary && item.readable });
            }
        }
        Ok(ChapterDirectoryPage { rows, catalog_rows, page: selection.page, pages: selection.pages, capacity: selection.capacity })
    }

    fn reader_directory_action(&mut self, value: &str) -> Result<()> {
        if self.reading.as_ref().is_none_or(|state| state.sheet != "toc") { return Ok(()); }
        if !matches!(value, "previous" | "next" | "locate" | "sort" | "sort:asc" | "sort:desc"
            | "filter:all" | "filter:unread" | "filter:readable" | "filter:downloaded") { return Ok(()); }
        let capacity = self.chapter_page_capacity();
        self.synchronize_reader_directory(capacity);
        if value == "locate" {
            let contains_current = self.reading.as_ref().is_some_and(|state|
                self.reader_directory_selection(state, capacity).episodes.iter().any(|episode| episode.id == state.episode_id));
            if !contains_current { return Ok(()); }
        }
        if let Some(state) = self.reading.as_mut() {
            let directory = &mut state.directory;
            directory.follow_current = false;
            match value {
                "previous" => directory.page = directory.page.saturating_sub(1).max(1),
                "next" => directory.page = (directory.page + 1).min(directory.pages),
                "locate" => directory.follow_current = true,
                "sort" | "sort:asc" | "sort:desc" => {
                    directory.descending = if value == "sort" { !directory.descending } else { value == "sort:desc" };
                    directory.page = 1;
                },
                _ => { directory.filter = value.trim_start_matches("filter:").into(); directory.page = 1; },
            }
        }
        self.synchronize_reader_directory(capacity);
        self.reader_overlay_refresh(true);
        Ok(())
    }

    fn reader_action_traced(&mut self, action: &str, value: &str, trace: Option<Operation>) -> Result<()> {
        if self.is_suspended() { return Ok(()); }
        // Retired overview intents must never recreate thumbnail jobs through scripts.
        if action == "grid" || action == "sheet" && value == "grid" {
            if self.reading.as_ref().is_some_and(|state| state.sheet == "grid" || state.thumbnails_rendering || state.thumbnails_pending) {
                self.cancel_reader_thumbnails();
                if let Some(state) = self.reading.as_mut() {
                    if state.sheet == "grid" { state.sheet.clear(); state.menu = false; }
                }
            }
            return Ok(());
        }
        if action == "sheet" && !["", "toc", "display", "light"].contains(&value) { return Ok(()); }
        if action == "turn" && value == "next" {
            self.collect_completed_reader_prediction(trace);
        }
        if self.reading.is_some() {
            self.defer_sleep_cover_for_reader_activity();
        }
        if action == "episode" && self.reading.as_ref().is_some_and(|state| state.episode_id == value) {
            if self.reader_directory_open() { self.close_detail_selection(); }
            if let Some(state) = self.reading.as_mut() { state.menu = false; state.sheet.clear(); }
            self.reader_overlay_refresh(false);
            return Ok(());
        }
        if matches!(action, "turn" | "page" | "source-page" | "seek" | "beginning" | "last-view"
            | "retry" | "episode" | "next" | "purchase" | "open-comic" | "open-episode")
            && (action != "turn" || value != "next") {
            if let Some(state) = self.reading.as_mut() {
                state.next_frame.cancel();
                state.next_frame_deferred = false;
                state.ahead_frame.cancel();
                state.ahead_frame_pending = false;
                if !matches!(action, "turn" | "page" | "source-page" | "seek" | "beginning" | "last-view") {
                    state.prepared_cache.clear();
                }
            }
        }
        if self.reading.as_ref().is_some_and(|state| state.sheet == "grid")
            && (matches!(action, "menu" | "refresh" | "back" | "shelf" | "turn" | "page" | "source-page"
                | "seek" | "beginning" | "last-view" | "retry" | "episode" | "next" | "purchase"
                | "open-comic" | "open-episode") || action == "sheet" && value != "grid") {
            self.cancel_reader_thumbnails();
        }
        if matches!(action, "turn" | "page" | "source-page" | "seek" | "retry" | "beginning" | "last-view") {
            if let Some(state) = self.reading.as_mut() { state.prefetch_held_after_sleep = false; }
        }
        if matches!(action, "turn" | "page" | "source-page" | "seek" | "beginning" | "last-view"
            | "retry" | "episode" | "next" | "purchase" | "open-comic" | "open-episode") {
            if self.reader_directory_open() { self.close_detail_selection(); }
            let closed = if let Some(state) = self.reading.as_mut() {
                let opened = state.menu || !state.sheet.is_empty();
                state.menu = false;
                state.sheet.clear();
                opened
            } else { false };
            if closed { self.reader_overlay_refresh(false); }
        }
        match action {
            "open-comic" => return self.open_reader_for_comic(value),
            "open-episode" => {
                if let Some((comic_id, episode_id)) = value.split_once(':') { return self.open_episode(comic_id, episode_id); }
                return Ok(());
            }
            "back" => return self.go_back(),
            "shelf" => {
                if self.reader_directory_open() { self.close_detail_selection(); }
                self.close_reader()?;
                self.navigate("shelf");
                return Ok(());
            }
            "menu" => {
                if self.reader_directory_open() { self.close_detail_selection(); }
                if let Some(state) = self.reading.as_mut() { state.menu = value == "open"; state.sheet.clear(); }
                self.reader_overlay_refresh(value == "open");
                return Ok(());
            }
            "sheet" => {
                let capacity = self.chapter_page_capacity();
                if value == "toc" || self.reader_directory_open() { self.close_detail_selection(); }
                if let Some(state) = self.reading.as_mut() {
                    state.menu = true;
                    state.sheet = value.to_owned();
                    if value == "toc" { state.directory = ChapterDirectory { capacity, ..Default::default() }; }
                }
                if value == "toc" {
                    self.catalog.detail = self.reading.as_ref().and_then(|state| state.detail.clone());
                    self.synchronize_reader_directory(capacity);
                }
                if value == "light" { self.query_reader_lights(); }
                self.reader_overlay_refresh(true);
                return Ok(());
            }
            "toc" => return self.reader_directory_action(value),
            "guidance" => {
                if let Some(state) = self.reading.as_mut() { state.guidance = false; }
                self.preferences.reader_guidance_seen = true;
                self.save_preferences()?;
                self.reader_overlay_refresh(false);
                return Ok(());
            }
            "brightness" | "warmth" => { self.change_reader_light(action, value); return Ok(()); }
            "refresh" => {
                if let Some(state) = self.reading.as_mut() { state.menu = false; state.sheet.clear(); }
                self.sync_presented_reader_dithering();
                if self.platform.capabilities().explicit_refresh {
                    if self.platform.submit_refresh(RefreshPlan { kind: RefreshKind::Full, rect: None }).is_err() { self.toast("common_not_supported"); }
                } else if !self.platform.is_kindle {
                    if let Some(ui) = self.ui.upgrade() { ui.window().request_redraw(); }
                } else { self.toast("common_not_supported"); }
                return Ok(());
            }
            "download" => {
                if let Some(id) = self.reading.as_ref().map(|state| state.episode_id.clone()) { self.enqueue_episode(&id, true)?; }
                return Ok(());
            }
            "purchase" | "next" => return self.open_reader_next(action == "purchase"),
            "episode" => {
                if let Some(comic) = self.reading.as_ref().map(|state| state.comic_id.clone()) { self.open_episode(&comic, value)?; }
                return Ok(());
            }
            "retry" => {
                if self.reading.as_ref().and_then(ReadingState::episode).is_some_and(|episode| !episode.readable_at(now())) {
                    if let Some((comic, episode)) = self.reading.as_ref().map(|state| (state.comic_id.clone(), state.episode_id.clone())) {
                        return self.request_reader_detail(&comic, Some(&episode));
                    }
                }
                let pending = self.reading.as_mut().and_then(|state| state.pending_index.take().map(|index| (state.generation, index, state.paged_anchor.clone(), state.comic_id.clone())));
                if let Some((generation, index, previous, comic_id)) = pending {
                    if let Some(previous) = previous { self.store.set_preference(&self.account, &format!("reader_previous_anchor_{comic_id}"), &previous)?; }
                    return self.install_reader_index(generation, index, None);
                }
                if self.reading.as_ref().is_some_and(|state| state.core.is_none()) {
                    if let Some((comic, episode)) = self.reading.as_ref().map(|state| (state.comic_id.clone(), state.episode_id.clone())) {
                        if episode.is_empty() { return self.open_reader_for_comic(&comic); }
                        return self.open_episode(&comic, &episode);
                    }
                }
                let needs_network = self.reading.as_ref().is_some_and(|state| state.error.as_deref() == Some(i18n::text("common_no_download").as_str()));
                if needs_network && !self.require_network("reader", "retry", "") && self.demo.is_none() { return Ok(()); }
                if let Some(state) = self.reading.as_mut() { state.error = None; state.version = state.version.wrapping_add(1); }
                self.enqueue_reader_prefetch(true)?;
                return self.request_reader_render();
            }
            _ => {}
        }
        if self.reading.is_none() { return Ok(()); }
        if action == "setting" { return self.change_reader_setting(value); }
        let queue = self.reading.as_ref().is_some_and(|state| state.core.is_none() || state.rendering
            && state.core.as_ref().is_some_and(|core| core.settings().mode != DisplayMode::Page || core.settings().fit != FitMode::Page));
        if queue {
            if let Some(state) = self.reading.as_mut() {
                if state.queued.len() < MAX_QUEUED_INTENTS {
                    state.queued.push_back((action.to_owned(), value.to_owned(), trace));
                    if let Some(trace) = trace { trace.mark("navigation_queued"); }
                } else if let Some(trace) = trace { trace.mark("navigation_queue_full"); }
            }
            return Ok(());
        }
        if action == "source-page" && self.reading.as_ref().is_some_and(|state| state.demo_strip) {
            self.change_reader_setting("mode:page")?;
        }
        let mut next = false;
        let mut changed = false;
        if let Some(state) = self.reading.as_mut() {
            let Some(core) = state.core.as_mut() else { return Ok(()); };
            match action {
                "turn" => {
                    let forward = value == "next";
                    if core.is_transition() && forward { next = true; }
                    else { changed = core.step(forward) != ReaderMove::AtStart; }
                }
                "page" | "source-page" => {
                    if let Ok(page) = value.parse::<usize>() {
                        core.set_page(page.saturating_sub(1).min(core.page_count() - 1))?;
                        changed = true;
                    }
                }
                "beginning" => { core.to_start()?; changed = true; }
                "last-view" => { core.back_to_last_view()?; changed = true; }
                "seek" => {
                    if let Ok(page) = value.parse::<usize>() {
                        if core.settings().mode == DisplayMode::Strip {
                            let target = page.saturating_sub(1).min(core.crop_count().saturating_sub(1));
                            while core.crop_index() < target { if core.step(true) != ReaderMove::Moved { break; } }
                            while core.crop_index() > target { if core.step(false) != ReaderMove::Moved { break; } }
                        } else { core.set_page(page.saturating_sub(1).min(core.page_count() - 1))?; }
                        changed = true;
                    }
                }
                _ => {}
            }
            if changed { state.version = state.version.wrapping_add(1); state.error = None; }
        }
        if next { return self.open_reader_next(false); }
        if changed {
            self.request_reader_render_traced(trace)?;
        } else if let Some(trace) = trace {
            trace.mark("navigation_unchanged");
        }
        Ok(())
    }

    fn open_reader_next(&mut self, purchase: bool) -> Result<()> {
        let next = self.reading.as_ref().and_then(|state| state.next_episode().cloned().map(|episode| (state.comic_id.clone(), episode)));
        let Some((comic, episode)) = next else { self.toast("read_latest_episode"); return Ok(()); };
        if purchase || !episode.readable_at(now()) {
            if purchase && episode.access == EpisodeAccess::Locked { self.save_reading_position()?; self.open_purchase(&episode.id)?; }
            else if purchase { self.toast("common_unavailable"); }
            return Ok(());
        }
        self.open_episode(&comic, &episode.id)
    }

    fn change_reader_setting(&mut self, setting: &str) -> Result<()> {
        let Some((key, value)) = setting.split_once(':') else { return Ok(()); };
        let hardware_y4_available = self.platform.hardware_y4_available();
        let Some(state) = self.reading.as_mut() else { return Ok(()); };
        if key == "refresh-policy" && normalized_refresh_mode(&state.saved.refresh_mode) == "fast" { return Ok(()); }
        if key == "refresh-mode" && ["normal", "fast"].contains(&value)
            && normalized_refresh_mode(&state.saved.refresh_mode) == value
            && state.core.as_ref().is_some_and(|core| core.settings().fast_mode == (value == "fast")) { return Ok(()); }
        let fit_trace = if key == "fit" && FitMode::parse(value).is_some() {
            Operation::new("reader")
        } else { None };
        if key == "fit" && FitMode::parse(value).is_some_and(|fit|
            state.saved.fit == value && state.core.as_ref().is_some_and(|core|
                core.settings().fit == fit && core.settings().zoom_ratio == 1.0))
        {
            if let Some(trace) = fit_trace { trace.mark("named_fit_unchanged"); }
            return Ok(());
        }
        if let Some(trace) = fit_trace {
            trace.record("named_fit_requested", &serde_json::json!({
                "requested_fit": value, "generation": state.generation, "version": state.version,
                "target": state.core.as_ref().map(reader_trace_geometry),
                "presented": state.presented_core.as_ref().map(reader_trace_geometry),
            }));
        }
        match key {
            "mode" if ["page", "panel", "strip"].contains(&value) => { state.saved.mode = value.into(); self.preferences.mode = value.into(); }
            "fit" if FitMode::parse(value).is_some() => { state.saved.fit = value.into(); }
            "direction" if ["ltr", "rtl"].contains(&value) => { state.saved.direction = value.into(); self.preferences.direction = value.into(); }
            "refresh-policy" if ["smart", "0", "1", "6"].contains(&value) => { state.saved.every = value.into(); self.preferences.every = value.into(); }
            "refresh-mode" if ["normal", "fast"].contains(&value) => {
                state.saved.refresh_mode = value.into(); self.preferences.refresh_mode = value.into();
            }
            "landscape-layout" if ["spread", "single"].contains(&value) => { state.saved.landscape = value.into(); self.preferences.landscape = value.into(); }
            "cover-alone" if ["on", "off"].contains(&value) => { state.saved.cover_alone = value == "on"; self.preferences.cover_alone = value == "on"; }
            "dither" if ["on", "off"].contains(&value) => { state.saved.dither = value == "on"; self.preferences.dither = value == "on"; }
            "dither-method" if ["off", "bayer8", "floyd_steinberg"].contains(&value) => {
                let method = if value == "off" { normalized_dither_method(&state.saved.dither_method) } else { value };
                state.saved.dither_method = method.into(); self.preferences.dither_method = method.into();
                state.saved.dither = value != "off"; self.preferences.dither = value != "off";
            }
            "show-footer" if ["on", "off"].contains(&value) => { state.saved.footer = value == "on"; self.preferences.footer = value == "on"; }
            _ => return Ok(()),
        }
        state.cancel_all_predictions();
        let saved = state.saved.clone();
        let comic = state.comic_id.clone();
        if key == "show-footer" {
            if let Some(core) = state.core.as_mut() {
                let mut settings = core.settings().clone();
                settings.footer = saved.footer;
                core.update_settings(settings)?;
            }
        } else if matches!(key, "dither" | "dither-method" | "refresh-mode") {
            if let Some(core) = state.core.as_mut() {
                let mut settings = core.settings().clone();
                settings.dither = saved.dither;
                settings.spatial_dither = Some(selected_spatial_dither(saved.dither, &saved.dither_method));
                settings.fast_mode = normalized_refresh_mode(&saved.refresh_mode) == "fast";
                settings.hardware_dither = reader_hardware_dither(&saved, hardware_y4_available);
                core.update_settings(settings)?;
            }
            state.version = state.version.wrapping_add(1);
            state.error = None;
        } else {
            let strip = saved.mode == "strip" && self.demo.as_ref().is_some_and(|demo| demo.strip.is_some());
            if strip != state.demo_strip { self.switch_demo_strip(strip)?; }
            if let Some(state) = self.reading.as_mut() {
                if let Some(core) = state.core.as_mut() {
                    let mut settings = reader_settings_for_display(&saved, self.options.landscape,
                        self.platform.logical_viewport_size(), hardware_y4_available);
                    if key == "fit" {
                        // A named fit is a fresh scale choice, not another multiplier.
                        settings.rotation = core.settings().rotation;
                        settings.zoom_ratio = 1.0;
                    }
                    core.update_settings(settings)?;
                    core.set_landscape(self.options.landscape);
                }
                state.version = state.version.wrapping_add(1);
                state.error = None;
            }
        }
        let saved_comic = self.store.set_preference(&self.account, &format!("reader_preferences_{comic}"), &saved);
        let saved_defaults = self.save_preferences();
        if saved_comic.is_err() || saved_defaults.is_err() { self.toast("common_storage_error"); }
        if key == "show-footer" { return Ok(()); }
        if key != "refresh-mode" && normalized_refresh_mode(&saved.refresh_mode) != "fast" {
            self.configure_reader_refresh()?;
        }
        if self.save_reading_position().is_err() { self.toast("common_storage_error"); }
        self.request_reader_render_traced(fit_trace)?;
        Ok(())
    }

    fn switch_demo_strip(&mut self, enable: bool) -> Result<()> {
        if self.reading.as_ref().is_none_or(|state| state.demo_strip == enable) { return Ok(()); }
        self.save_reading_position()?;
        let Some(state) = self.reading.as_mut() else { return Ok(()); };
        if state.demo_strip == enable { return Ok(()); }
        state.cancel_all_predictions();
        let Some(index) = state.original_index.clone() else { return Ok(()); };
        if let Some((anchor, false)) = state.displayed_anchor(now()) {
            state.paged_anchor = Some(anchor);
        }
        let settings = reader_settings_for_display(&state.saved, self.options.landscape,
            self.platform.logical_viewport_size(), self.platform.hardware_y4_available());
        let mut core = if enable {
            let page_id = hex_digest(format!("design-strip:{}:{}", index.episode_id, index.revision).as_bytes());
            let strip_index = ImageIndex { episode_id: format!("{}:design-strip", index.episode_id),
                revision: format!("{}:strip", index.revision), images: vec![PageDescriptor { id: page_id, index: 0, width: 0, height: 0 }],
                ..Default::default() };
            let mut core = ReaderCore::new(strip_index, settings.clone())?;
            if let Some(anchor) = self.store.preference::<ReadingAnchor>(&self.account, &format!("reader_strip_anchor_{}", state.episode_id))? {
                if anchor.revision == core.index().revision { core.restore(&anchor)?; }
            }
            core
        } else {
            let mut core = ReaderCore::new(index, settings.clone())?;
            if let Some(anchor) = state.paged_anchor.as_ref() { core.restore(anchor)?; }
            attach_demo_panels(&mut core, self.demo.as_deref())?;
            core
        };
        core.update_settings(settings)?;
        core.set_landscape(self.options.landscape);
        state.core = Some(core);
        state.demo_strip = enable;
        state.version = state.version.wrapping_add(1);
        Ok(())
    }

    fn configure_reader_refresh(&self) -> Result<()> {
        let policy = self.reading.as_ref().map_or(self.preferences.every.as_str(), |state| state.saved.every.as_str());
        self.platform.set_reader_refresh_interval(if policy == "smart" { 0 } else { policy.parse().unwrap_or(6) })?;
        Ok(())
    }

    fn reader_files(&self, state: &ReadingState) -> Option<ReaderFiles> {
        if let Some(demo) = self.demo.as_ref() {
            Some(ReaderFiles::Demo { paths: demo.pages.get(&state.episode_id).cloned().unwrap_or_default(),
                strip: demo.strip.clone(), strip_active: state.demo_strip })
        } else { state.page_resolver.clone().or_else(|| self.downloads.as_ref().map(|manager| manager.page_resolver())).map(ReaderFiles::Account) }
    }

    /// Accept an already queued prediction while its origin is still current.
    /// Input can precede the event-loop wakeup that would normally deliver it.
    /// This does not wait for a worker or publish pixels: the ordinary render
    /// path still verifies the source before reusing a retained frame.
    fn collect_completed_reader_prediction(&mut self, trace: Option<Operation>) {
        if self.is_suspended() || self.route != "reader" || self.preferences.preload == 0 { return; }
        let Some(state) = self.reading.as_ref() else { return; };
        let NextFrameSlot::Preparing { key, cancelled } = &state.next_frame else { return; };
        if cancelled.load(Ordering::Acquire)
            || !state.episode().is_some_and(|episode| episode.readable_at(now())) { return; }
        let Some(presented) = state.presented_core.as_ref() else { return; };
        let viewport = self.reader_render_viewport(presented.settings());
        if !key.origin_is_current(state, self.epoch, viewport, self.options.landscape) { return; }
        let Some(sequence) = self.pending.get("reader-prepare-next").copied() else { return; };
        let Some(event) = self.jobs.take_ready_speculative(self.epoch, sequence, "reader-prepare-next") else { return; };
        // Taking a current envelope retires its mailbox token, exactly as tick
        // does. The independent App pending/epoch guards remain authoritative.
        if event.epoch == self.epoch && self.pending.get(&event.key) == Some(&event.sequence) {
            self.pending.remove(&event.key);
            self.view_dirty.job(&event.key);
            (event.apply)(self);
            if let Some(trace) = trace {
                trace.record("prepared_frame_delivery_before_navigation", &serde_json::json!({
                    "retained": self.reading.as_ref().is_some_and(|state| matches!(state.next_frame, NextFrameSlot::Ready(_))),
                }));
            }
        }
    }

    fn retire_next_frame(&mut self) {
        if let Some(state) = self.reading.as_mut() {
            state.next_frame.cancel();
            state.next_frame = NextFrameSlot::Empty;
            state.next_frame_retry_pending = false;
            state.next_frame_waiting_for_idle = false;
            state.next_frame_deferred = false;
            state.ahead_frame.cancel();
            state.ahead_frame = NextFrameSlot::Empty;
            state.ahead_frame_pending = false;
            state.prepared_cache.clear();
        }
        self.invalidate("reader-prepare-next");
        self.invalidate("reader-prepare-ahead");
    }

    /// Consume deferred work only after actual computation and result capacity
    /// are idle. Waiting observes metadata without admission attempts or timers.
    pub(super) fn retry_next_frame_after_delivery(&mut self) {
        if self.is_suspended() || self.route != "reader" || self.preferences.preload == 0 { return; }
        if !crate::source::work::speculative_admission_idle() || !self.jobs.speculative_delivery_available() { return; }
        let retry = self.reading.as_mut()
            .is_some_and(|state| {
                let retry = state.next_frame_retry_pending || state.next_frame_waiting_for_idle;
                state.next_frame_retry_pending = false;
                state.next_frame_waiting_for_idle = false;
                retry
            });
        if retry { self.request_next_frame(); }
    }

    /// Schedule deferred lookahead (`N+1` worker spawn after active page
    /// presentation, and `N+2`/`N+3` after `N+1` has settled) on the next idle
    /// event-loop turn so background decode/dither never contends with the
    /// active frame's framebuffer write and EPDC submission.
    pub(super) fn drive_ahead_frame_after_idle(&mut self, jobs_applied: bool) {
        if self.is_suspended() || self.route != "reader" || self.preferences.preload == 0 { return; }
        let (next_deferred, ahead_pending) = self.reading.as_ref().map_or((false, false), |state| {
            (state.next_frame_deferred, state.ahead_frame_pending)
        });
        if !next_deferred && !ahead_pending { return; }
        if jobs_applied {
            self.jobs.wake_next_turn();
            return;
        }
        if next_deferred {
            if let Some(state) = self.reading.as_mut() { state.next_frame_deferred = false; }
            self.request_next_frame();
            if self.reading.as_ref().is_some_and(|state| state.ahead_frame_pending) {
                self.jobs.wake_next_turn();
            }
            return;
        }
        if self.preferences.preload <= 1 { return; }
        if !crate::source::work::speculative_admission_idle() || !self.jobs.speculative_delivery_available() { return; }
        if let Some(state) = self.reading.as_mut() { state.ahead_frame_pending = false; }
        self.request_ahead_frame();
    }

    /// Optional work reports a real drain; the ordinary next UI tick retries
    /// only after both computation and the result lane are actually available.
    pub(super) fn retry_reader_prefetch_after_optional_cover_drain(&mut self) {
        if self.route == "reader" && self.preferences.preload > 0 {
            if let Some(state) = self.reading.as_mut() { state.next_frame_retry_pending = true; }
        }
    }

    /// Honor the existing preload preference without moving the live reader.
    /// Re-enabling offers one immediate attempt and retries after real idle.
    pub(super) fn reader_preload_changed(&mut self) {
        if self.preferences.preload == 0 { self.retire_next_frame(); }
        else { self.request_next_frame(); }
    }

    pub(super) fn reader_refresh_mode_changed(&mut self) -> Result<()> {
        let Some(state) = self.reading.as_mut() else { return Ok(()); };
        let mode = normalized_refresh_mode(&self.preferences.refresh_mode);
        let fast_mode = mode == "fast";
        if state.saved.refresh_mode == mode && state.core.as_ref().is_some_and(|core| core.settings().fast_mode == fast_mode) {
            return Ok(());
        }
        state.saved.refresh_mode = mode.into();
        let saved = state.saved.clone();
        let comic = state.comic_id.clone();
        if let Some(core) = state.core.as_mut() {
            let mut settings = core.settings().clone();
            settings.fast_mode = fast_mode;
            settings.hardware_dither = reader_hardware_dither(&saved, self.platform.hardware_y4_available());
            core.update_settings(settings)?;
        }
        state.cancel_all_predictions();
        state.version = state.version.wrapping_add(1);
        state.error = None;
        if self.store.set_preference(&self.account, &format!("reader_preferences_{comic}"), &saved).is_err() {
            self.toast("common_storage_error");
        }
        self.view_dirty.mark(super::View::Reader);
        self.request_reader_render()
    }

    pub(super) fn reader_dither_preferences_changed(&mut self) -> Result<()> {
        let Some(state) = self.reading.as_mut() else { return Ok(()); };
        let method = normalized_dither_method(&self.preferences.dither_method);
        if state.saved.dither == self.preferences.dither && state.saved.dither_method == method {
            return Ok(());
        }
        state.saved.dither = self.preferences.dither;
        state.saved.dither_method = method.into();
        let saved = state.saved.clone();
        let comic = state.comic_id.clone();
        if let Some(core) = state.core.as_mut() {
            let mut settings = core.settings().clone();
            settings.dither = saved.dither;
            settings.spatial_dither = Some(selected_spatial_dither(saved.dither, &saved.dither_method));
            settings.hardware_dither = false;
            core.update_settings(settings)?;
        }
        state.cancel_all_predictions();
        state.version = state.version.wrapping_add(1);
        state.error = None;
        if self.store.set_preference(&self.account, &format!("reader_preferences_{comic}"), &saved).is_err() {
            self.toast("common_storage_error");
        }
        self.view_dirty.mark(super::View::Reader);
        self.request_reader_render()
    }

    /// Promote an already-prepared `N+1` frame synchronously with zero I/O, or
    /// defer spawning the speculative background worker until the next idle
    /// event-loop turn after the current page has been written and submitted.
    fn schedule_next_frame_after_present(&mut self) {
        if self.preferences.preload == 0 { self.retire_next_frame(); return; }
        if self.is_suspended() || self.route != "reader" { return; }
        let Some(state) = self.reading.as_ref() else { return; };
        let Some(presented) = state.presented_core.as_ref() else { return; };
        let viewport = self.reader_render_viewport(presented.settings());
        let valid_slot = match &state.next_frame {
            NextFrameSlot::Empty => true,
            NextFrameSlot::Preparing { key, .. } =>
                key.origin_is_current(state, self.epoch, viewport, self.options.landscape),
            NextFrameSlot::Ready(frame) =>
                frame.key.origin_is_current(state, self.epoch, viewport, self.options.landscape),
        };
        if !valid_slot {
            if let Some(state) = self.reading.as_mut() { state.next_frame.cancel(); }
        }
        let Some(state) = self.reading.as_ref() else { return; };
        if !matches!(state.next_frame, NextFrameSlot::Empty)
            || state.loading || state.rendering || !state.queued.is_empty() || state.error.is_some()
            || state.demo_strip || state.cancelled.load(Ordering::Acquire)
            || !state.has_presented_page()
            || !state.episode().is_some_and(|episode| episode.readable_at(now()))
        { return; }
        let Some(presented) = state.presented_core.as_ref() else { return; };
        if presented.is_transition() || presented.is_spread()
            || presented.settings().mode != DisplayMode::Page
            || !matches!(presented.settings().fit,
                FitMode::Page | FitMode::Original | FitMode::Height | FitMode::Width)
        { return; }
        let origin = FrameInput::new(presented);
        if !state.core.as_ref().is_some_and(|core| origin.matches(core)) { return; }
        let mut core = presented.clone();
        if core.step(true) != ReaderMove::Moved || core.is_transition() || core.is_spread()
            || core.page_index() == presented.page_index()
        { return; }
        let key = NextFrameKey { epoch: self.epoch, generation: state.generation,
            origin_version: state.version, origin, target: FrameInput::new(&core),
            viewport, landscape: self.options.landscape };
        let cached = self.reading.as_mut().and_then(|state| {
            state.take_prepared_cache(self.epoch, &core, viewport, self.options.landscape)
        });
        if let Some(cached) = cached {
            let promoted = cached.into_next_frame(key);
            let retained_bytes = promoted.retained_bytes();
            if retained_bytes <= NEXT_FRAME_BYTES {
                if let Some(state) = self.reading.as_mut() {
                    state.trim_prepared_cache_to_budget(retained_bytes);
                    state.next_frame = NextFrameSlot::Ready(Box::new(promoted));
                    state.next_frame_deferred = false;
                    if self.preferences.preload > 1 {
                        state.ahead_frame_pending = true;
                        self.jobs.wake_next_turn();
                    }
                }
                return;
            }
        }
        if let Some(state) = self.reading.as_mut() {
            state.next_frame_deferred = true;
        }
        self.jobs.wake_next_turn();
    }

    fn request_next_frame(&mut self) {
        if let Some(state) = self.reading.as_mut() {
            state.next_frame_retry_pending = false;
            state.next_frame_waiting_for_idle = false;
            state.next_frame_deferred = false;
        }
        if self.preferences.preload == 0 { self.retire_next_frame(); return; }
        if self.is_suspended() || self.route != "reader" { return; }
        let Some(state) = self.reading.as_ref() else { return; };
        let Some(presented) = state.presented_core.as_ref() else { return; };
        let viewport = self.reader_render_viewport(presented.settings());
        let valid_slot = match &state.next_frame {
            NextFrameSlot::Empty => true,
            NextFrameSlot::Preparing { key, .. } =>
                key.origin_is_current(state, self.epoch, viewport, self.options.landscape),
            NextFrameSlot::Ready(frame) =>
                frame.key.origin_is_current(state, self.epoch, viewport, self.options.landscape),
        };
        if !valid_slot {
            if let Some(state) = self.reading.as_mut() { state.next_frame.cancel(); }
        }
        let Some(state) = self.reading.as_ref() else { return; };
        if !matches!(state.next_frame, NextFrameSlot::Empty)
            || state.loading || state.rendering || !state.queued.is_empty() || state.error.is_some()
            || state.demo_strip || state.cancelled.load(Ordering::Acquire)
            || !state.has_presented_page()
            || !state.episode().is_some_and(|episode| episode.readable_at(now())) { return; }
        let Some(presented) = state.presented_core.as_ref() else { return; };
        if presented.is_transition() || presented.is_spread()
            || presented.settings().mode != DisplayMode::Page
            || !matches!(presented.settings().fit,
                FitMode::Page | FitMode::Original | FitMode::Height | FitMode::Width) { return; }
        let origin = FrameInput::new(presented);
        if !state.core.as_ref().is_some_and(|core| origin.matches(core)) { return; }
        let mut core = presented.clone();
        if core.step(true) != ReaderMove::Moved || core.is_transition() || core.is_spread()
            || core.page_index() == presented.page_index() { return; }
        let key = NextFrameKey { epoch: self.epoch, generation: state.generation,
            origin_version: state.version, origin, target: FrameInput::new(&core),
            viewport, landscape: self.options.landscape };
        // Promote an already-prepared frame (e.g. N+2 from lookahead or N-1 on
        // back-and-forth) straight into the primary next-frame slot with zero I/O.
        let cached = self.reading.as_mut().and_then(|state| {
            state.take_prepared_cache(self.epoch, &core, viewport, self.options.landscape)
        });
        if let Some(cached) = cached {
            let promoted = cached.into_next_frame(key.clone());
            let retained_bytes = promoted.retained_bytes();
            if retained_bytes <= NEXT_FRAME_BYTES {
                if let Some(state) = self.reading.as_mut() {
                    state.trim_prepared_cache_to_budget(retained_bytes);
                    state.next_frame = NextFrameSlot::Ready(Box::new(promoted));
                    if self.preferences.preload > 1 {
                        state.ahead_frame_pending = true;
                    }
                }
                return;
            }
        }
        let defer_rgb = self.platform.supports_direct_reader_frame()
            && !self.options.landscape;
        let bytes_per_pixel = if defer_rgb { 1u64 } else { 3u64 };
        // The exact allocation is checked again after rendering. This lower
        // bound rejects oversized canvases before pixel work or source I/O.
        let planned_bytes = u64::from(viewport.width).saturating_mul(u64::from(viewport.height))
            .saturating_mul(bytes_per_pixel).saturating_add(std::mem::size_of::<NextFrame>() as u64)
            .saturating_add(key.allocated_bytes())
            .saturating_add(core.retained_preparation_metadata_bytes());
        if planned_bytes > NEXT_FRAME_BYTES { return; }
        let Some(state) = self.reading.as_ref() else { return; };
        let Some(files) = self.reader_files(state) else { return; };
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let worker_key = key.clone();
        let apply_key = key.clone();
        let apply_cancelled = cancelled.clone();
        let trace = Operation::new("reader-prepare");
        if let Some(state) = self.reading.as_mut() {
            state.next_frame = NextFrameSlot::Preparing { key, cancelled: cancelled.clone() };
        }
        let admitted = self.background_speculative("reader-prepare-next", trace, cancelled,
            move || {
                let mut profile = trace.map(|_| crate::reader::ReaderPreparationProfile::default());
                let measured = trace.map(|_| Span::start());
                let result = prepare_next_frame_mode(core, worker_key, &files, &worker_cancelled,
                    profile.as_mut(), defer_rgb);
                if let Some(trace) = trace {
                    record_pixel_prepare(trace, profile.as_ref(), result.as_ref().ok().and_then(|frame| frame.as_ref()).map(|next| &next.frame));
                    trace.record("next_frame_preparation", &serde_json::json!({
                        "ready": result.as_ref().is_ok_and(Option::is_some),
                        "cancelled": worker_cancelled.load(Ordering::Acquire),
                        "elapsed": measured.map(Span::finish), "profile": profile,
                        "stage_scope": crate::reader::ReaderPreparationProfile::STAGE_SCOPE,
                    }));
                }
                result
            }, move |app, result| app.apply_next_frame(apply_key, apply_cancelled, trace, result));
        if !admitted {
            if let Some(state) = self.reading.as_mut() {
                state.next_frame = NextFrameSlot::Empty;
                state.next_frame_waiting_for_idle = true;
            }
            if let Some(trace) = trace { trace.mark("next_frame_admission_skipped"); }
        }
    }

    fn apply_next_frame(&mut self, key: NextFrameKey, cancelled: Arc<AtomicBool>,
        trace: Option<Operation>, result: Result<Option<NextFrame>>,
    ) {
        let Some(state) = self.reading.as_ref() else { return; };
        if !matches!(&state.next_frame, NextFrameSlot::Preparing { key: active, cancelled: token }
            if active == &key && Arc::ptr_eq(token, &cancelled)) { return; }
        let current = state.presented_core.as_ref().is_some_and(|presented| {
            let viewport = self.reader_render_viewport(presented.settings());
            key.origin_is_current(state, self.epoch, viewport, self.options.landscape)
        }) && !self.is_suspended() && self.route == "reader" && self.preferences.preload > 0
            && !cancelled.load(Ordering::Acquire)
            && state.episode().is_some_and(|episode| episode.readable_at(now()));
        let retry = cancelled.load(Ordering::Acquire) && self.epoch == key.epoch
            && state.generation == key.generation;
        let Some(state) = self.reading.as_mut() else { return; };
        state.next_frame = NextFrameSlot::Empty;
        match result {
            Ok(Some(frame)) if current => {
                let retained_bytes = frame.retained_bytes();
                if frame.key == key && retained_bytes <= NEXT_FRAME_BYTES {
                    state.trim_prepared_cache_to_budget(retained_bytes);
                    state.next_frame = NextFrameSlot::Ready(Box::new(frame));
                    if self.preferences.preload > 1 {
                        state.ahead_frame_pending = true;
                    }
                    if let Some(trace) = trace {
                        trace.record("next_frame_retained", &serde_json::json!({"retained_bytes": retained_bytes}));
                    }
                }
            }
            other => drop(other),
        }
        // An obsolete worker can finish after the replacement foreground frame.
        // Its callback still owns the sole speculative delivery permit here.
        // Offer the new origin once, after this callback returns to the UI tick.
        state.next_frame_retry_pending |= retry;
    }

    /// Pre-render additional sequential pages (`N+2`, `N+3`) into `prepared_cache`
    /// while `N+1` is already ready, sharing the single speculative worker lane
    /// and the same `NEXT_FRAME_BYTES` budget.
    fn request_ahead_frame(&mut self) {
        if self.preferences.preload <= 1 || self.is_suspended() || self.route != "reader" { return; }
        let Some(state) = self.reading.as_ref() else { return; };
        if !matches!(state.next_frame, NextFrameSlot::Ready(_))
            || !matches!(state.ahead_frame, NextFrameSlot::Empty)
            || state.loading || state.rendering || !state.queued.is_empty() || state.error.is_some()
            || state.demo_strip || state.cancelled.load(Ordering::Acquire)
            || !state.has_presented_page()
            || !state.episode().is_some_and(|episode| episode.readable_at(now()))
        { return; }
        let Some(presented) = state.presented_core.as_ref() else { return; };
        if presented.is_transition() || presented.is_spread()
            || presented.settings().mode != DisplayMode::Page
            || !matches!(presented.settings().fit,
                FitMode::Page | FitMode::Original | FitMode::Height | FitMode::Width)
        { return; }
        let origin = FrameInput::new(presented);
        if !state.core.as_ref().is_some_and(|core| origin.matches(core)) { return; }
        let viewport = self.reader_render_viewport(presented.settings());
        let defer_rgb = self.platform.supports_direct_reader_frame()
            && !self.options.landscape;
        let bytes_per_pixel = if defer_rgb { 1u64 } else { 3u64 };
        let lookahead = self.preferences.preload.min(3) as usize;
        let mut core = presented.clone();
        // Step past N+1 (already in `state.next_frame`).
        if core.step(true) != ReaderMove::Moved || core.is_transition() || core.is_spread()
            || core.page_index() == presented.page_index()
        { return; }
        let mut chosen = None;
        for _ in 2..=lookahead {
            let previous_page = core.page_index();
            if core.step(true) != ReaderMove::Moved || core.is_transition() || core.is_spread()
                || core.page_index() == previous_page
            { break; }
            if !state.has_cached_target(self.epoch, &core, viewport, self.options.landscape) {
                chosen = Some(core.clone());
                break;
            }
        }
        let Some(core) = chosen else { return; };
        let key = NextFrameKey {
            epoch: self.epoch, generation: state.generation, origin_version: state.version,
            origin, target: FrameInput::new(&core), viewport, landscape: self.options.landscape,
        };
        let planned_bytes = u64::from(viewport.width).saturating_mul(u64::from(viewport.height))
            .saturating_mul(bytes_per_pixel).saturating_add(std::mem::size_of::<CachedPreparedFrame>() as u64)
            .saturating_add(key.allocated_bytes())
            .saturating_add(core.retained_preparation_metadata_bytes());
        // Require the new lookahead frame to fit alongside `next_frame` and
        // already-cached frames without evicting closer pages.
        if state.total_prepared_bytes().saturating_add(planned_bytes) > NEXT_FRAME_BYTES {
            return;
        }
        let Some(files) = self.reader_files(state) else { return; };
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let worker_key = key.clone();
        let apply_key = key.clone();
        let apply_cancelled = cancelled.clone();
        if let Some(state) = self.reading.as_mut() {
            state.ahead_frame = NextFrameSlot::Preparing { key, cancelled: cancelled.clone() };
        }
        let admitted = self.background_speculative("reader-prepare-ahead", None, cancelled,
            move || prepare_next_frame_mode(core, worker_key, &files, &worker_cancelled, None, defer_rgb),
            move |app, result| app.apply_ahead_frame(apply_key, apply_cancelled, result));
        if !admitted {
            if let Some(state) = self.reading.as_mut() {
                state.ahead_frame = NextFrameSlot::Empty;
                state.ahead_frame_pending = true;
            }
        }
    }

    fn apply_ahead_frame(&mut self, key: NextFrameKey, cancelled: Arc<AtomicBool>,
        result: Result<Option<NextFrame>>,
    ) {
        let Some(state) = self.reading.as_ref() else { return; };
        if !matches!(&state.ahead_frame, NextFrameSlot::Preparing { key: active, cancelled: token }
            if active == &key && Arc::ptr_eq(token, &cancelled)) { return; }
        let current = state.presented_core.as_ref().is_some_and(|presented| {
            let viewport = self.reader_render_viewport(presented.settings());
            key.origin_is_current(state, self.epoch, viewport, self.options.landscape)
        }) && !self.is_suspended() && self.route == "reader" && self.preferences.preload > 1
            && !cancelled.load(Ordering::Acquire)
            && state.episode().is_some_and(|episode| episode.readable_at(now()));
        let Some(state) = self.reading.as_mut() else { return; };
        state.ahead_frame = NextFrameSlot::Empty;
        if let Ok(Some(frame)) = result && current && frame.key == key {
            let cached = CachedPreparedFrame {
                epoch: key.epoch,
                generation: key.generation,
                target: key.target,
                viewport: key.viewport,
                landscape: key.landscape,
                core: frame.core,
                frame: frame.frame,
                proof: frame.proof,
                preparation: frame.preparation,
                source_stamp: frame.source_stamp,
            };
            let entry_bytes = cached.retained_bytes();
            if state.total_prepared_bytes().saturating_add(entry_bytes) <= NEXT_FRAME_BYTES {
                state.insert_prepared_cache(cached);
                if self.preferences.preload > 2 {
                    state.ahead_frame_pending = true;
                }
            }
        }
    }

    fn request_reader_render(&mut self) -> Result<()> {
        self.request_reader_render_traced(None)
    }

    fn request_reader_render_traced(&mut self, requested_trace: Option<Operation>) -> Result<()> {
        if self.preferences.preload == 0 { self.retire_next_frame(); }
        if self.is_suspended() || self.route != "reader" { return Ok(()); }
        let new_activity = self.reading.as_ref().is_some_and(|state| state.cover_activity_version != state.version);
        if new_activity {
            self.defer_sleep_cover_for_reader_activity();
            if let Some(state) = self.reading.as_mut() { state.cover_activity_version = state.version; }
        }
        let requested_viewport = self.reading.as_ref().and_then(|state| state.core.as_ref())
            .map(|core| self.reader_render_viewport(core.settings()));
        if let Some(state) = self.reading.as_mut() { state.requested_viewport = requested_viewport; }
        if let Some(state) = self.reading.as_mut() {
            if matches!(state.next_frame, NextFrameSlot::Preparing { .. }) { state.next_frame.cancel(); }
            if matches!(state.ahead_frame, NextFrameSlot::Preparing { .. }) { state.ahead_frame.cancel(); }
            state.next_frame_deferred = false;
            state.ahead_frame_pending = false;
        }
        let Some(state) = self.reading.as_ref() else { return Ok(()); };
        if state.cancel_obsolete_render() {
            if let Some(trace) = requested_trace {
                trace.record("obsolete_render_cancel_requested", &serde_json::json!({
                    "rendering_version": state.rendering_version, "target_version": state.version,
                }));
            }
        }
        if let Some(episode) = state.episode().filter(|episode| !episode.readable_at(now())) {
            self.fail_reader(reader_blocked_message(episode, now()));
            return Ok(());
        }
        if state.rendering {
            if let Some(state) = self.reading.as_mut() {
                state.render_again = true;
                if let Some(trace) = requested_trace {
                    if let Some(previous) = state.performance_request.replace(trace) {
                        previous.mark("request_superseded");
                    }
                    trace.mark("render_deferred");
                }
            }
            return Ok(());
        }
        let pending_trace = state.performance_request;
        let trace = requested_trace.or(pending_trace).or_else(|| Operation::new("reader"));
        if let (Some(previous), Some(requested)) = (pending_trace, requested_trace) {
            if previous.id() != requested.id() { previous.mark("request_superseded"); }
        }
        let first_request = requested_trace.is_some() || pending_trace.is_none();
        if first_request {
            if let Some(trace) = trace {
                trace.record("render_request", &serde_json::json!({
                    "epoch": self.epoch, "generation": state.generation, "version": state.version,
                    "source_kind": if self.demo.is_some() { "demo" } else { "receipt" },
                    "target": state.core.as_ref().map(reader_trace_geometry),
                    "presented": state.presented_core.as_ref().map(reader_trace_geometry),
                }));
            }
        }
        let Some(core) = state.core.clone() else { return Ok(()); };
        if core.is_transition() {
            self.platform.set_reader_performance_operation(None);
            if let Some(trace) = trace { trace.mark("reader_transition"); }
            if let Some(state) = self.reading.as_mut() {
                state.cancel_all_predictions();
                state.loading = false; state.error = None; state.missing_pages.clear();
                state.presented_core = Some(core); state.presented_strip = state.demo_strip;
                state.presented_proof = None;
            }
            self.sync_presented_reader_dithering();
            self.queue_reading_position()?;
            self.reader_turn_refresh(0.0, true, false);
            return Ok(());
        }
        let Some(files) = self.reader_files(state) else {
            // A manager temporarily belongs to a recovery/removal worker. Its return
            // synchronizes the current reader lease and resumes this local lookup.
            if self.demo.is_none() && self.downloads.is_none() {
                if let Some(state) = self.reading.as_mut() {
                    state.loading = true; state.error = None; state.performance_request = trace;
                }
                if first_request {
                    if let Some(trace) = trace { trace.mark("awaiting_resolver"); }
                }
            } else { self.fail_reader("common_no_download"); }
            return Ok(());
        };
        let generation = state.generation;
        let version = state.version;
        let cancelled = Arc::new(AtomicBool::new(false));
        let viewport = self.reader_render_viewport(core.settings());
        let overview_size = if self.is_scribe() { (88, 125) } else { (58, 84) };
        let matches_next = self.preferences.preload > 0 && matches!(&state.next_frame, NextFrameSlot::Ready(frame)
            if frame.key.target_is_current(state, self.epoch, viewport, self.options.landscape));
        let mut next_frame = self.reading.as_mut().and_then(|state| state.next_frame.take_matching(|_| matches_next));
        if next_frame.is_none() && self.preferences.preload > 0 {
            let cached = self.reading.as_mut().and_then(|state| {
                state.take_prepared_cache(self.epoch, &core, viewport, self.options.landscape)
            });
            if let Some(cached) = cached {
                let target = FrameInput::new(&core);
                let key = NextFrameKey {
                    epoch: self.epoch, generation, origin_version: version.wrapping_sub(1),
                    origin: target.clone(), target, viewport, landscape: self.options.landscape,
                };
                next_frame = Some(cached.into_next_frame(key));
            }
        }
        if let Some(trace) = trace {
            trace.record("prepared_frame_lookup", &serde_json::json!({"candidate": next_frame.is_some()}));
        }
        // Synchronous in-memory fast path for Kindle direct-write hits whose
        // receipt generation (account) or file stat stamp (demo) is unchanged.
        // Eliminates the Tokio worker spawn, compute semaphore, file re-hash,
        // and wakeup-pipe round-trip while preserving full background recheck
        // whenever any receipt/file changes or direct-write is inactive.
        let fast_hit_valid = self.platform.supports_direct_reader_frame()
            && !self.options.landscape
            && next_frame.as_ref().is_some_and(|next| {
                next.preparation == core.source_preparation(viewport)
                    && next.key.target.matches(&core)
                    && next.source_stamp.as_ref().is_some_and(|stamp| {
                        source_stamp_valid(stamp, &files, core.index(), core.page_index())
                    })
            });
        if fast_hit_valid {
            let next = next_frame.expect("fast_hit_valid implies next_frame is Some");
            if let Some(trace) = trace {
                trace.mark("prepared_frame_hit");
            }
            if let Some(state) = self.reading.as_mut() {
                state.render_cancelled = cancelled;
                state.rendering = true;
                state.rendering_version = Some(version);
                state.rendering_viewport = Some(viewport);
                state.render_again = false;
                state.loading = true;
                state.render_started = Some(Instant::now());
                state.error = None;
                state.missing_pages.clear();
                state.performance_request = None;
            }
            self.apply_prepared_reader(
                generation,
                version,
                trace,
                Ok(PreparedReader {
                    core: next.core,
                    outcome: PreparedOutcome::Ready(next.frame),
                    presented_proof: Some((next.proof, next.preparation, next.source_stamp)),
                }),
            );
            return Ok(());
        }
        if let Some(state) = self.reading.as_mut() {
            state.render_cancelled = cancelled.clone();
            state.rendering = true; state.rendering_version = Some(version);
            state.rendering_viewport = Some(viewport);
            state.render_again = false; state.loading = true;
            state.render_started = Some(Instant::now()); state.error = None; state.missing_pages.clear();
            state.performance_request = None;
        }
        let defer_rgb = self.platform.supports_direct_reader_frame()
            && !self.options.landscape;
        self.background_traced("reader-render", trace, move || {
            let mut core = core;
            let mut profile = trace.map(|_| crate::reader::ReaderPreparationProfile::default());
            let measured = trace.map(|_| Span::start());
            let (prepared, presented_proof) = if cancelled.load(Ordering::Acquire) {
                (Ok(PreparedOutcome::Cancelled), None)
            } else if let Some(next_frame) = next_frame {
                reuse_next_frame_mode_with_proof(&mut core, next_frame, &files, viewport, overview_size,
                    &cancelled, profile.as_mut(), trace, defer_rgb)
            } else {
                prepare_reader_frame_profiled_mode_with_proof(&mut core, &files, viewport, overview_size,
                    &cancelled, profile.as_mut(), defer_rgb)
            };
            let elapsed = measured.map(Span::finish);
            if let Some(trace) = trace {
                record_pixel_prepare(trace, profile.as_ref(), match &prepared {
                    Ok(PreparedOutcome::Ready(frame)) => Some(frame), _ => None,
                });
                let outcome = match &prepared {
                    Ok(PreparedOutcome::Ready(_)) => "ready",
                    Ok(PreparedOutcome::Missing(_)) => "missing",
                    Ok(PreparedOutcome::Cancelled) => "cancelled",
                    Ok(PreparedOutcome::Failed) => "failed",
                    Err(_) => "failed",
                };
                trace.record("reader_preparation", &serde_json::json!({
                    "outcome": outcome, "elapsed": elapsed, "profile": profile,
                    "stage_scope": crate::reader::ReaderPreparationProfile::STAGE_SCOPE,
                }));
            }
            let outcome = prepared.unwrap_or(PreparedOutcome::Failed);
            let presented_proof = if matches!(outcome, PreparedOutcome::Ready(_)) { presented_proof } else { None };
            Ok(PreparedReader { core, outcome, presented_proof })
        }, move |app, result| app.apply_prepared_reader(generation, version, trace, result));
        Ok(())
    }

    fn apply_prepared_reader(&mut self, generation: u64, version: u64, trace: Option<Operation>, result: Result<PreparedReader>) {
            let app = self;
            if !app.reader_is_current(generation) {
                if let Some(trace) = trace { trace.mark("reader_generation_retired"); }
                return;
            }
            if !app.reading.as_ref().is_some_and(|state| state.rendering_version == Some(version)) {
                if let Some(trace) = trace { trace.mark("reader_render_retired"); }
                return;
            }
            let current_viewport = app.reading.as_ref().and_then(|state| state.core.as_ref())
                .map(|core| app.reader_render_viewport(core.settings()));
            let rendered_viewport = app.reading.as_ref().and_then(|state| state.rendering_viewport);
            let viewport_stale = match (rendered_viewport, current_viewport) {
                (Some(rendered), Some(current)) => rendered != current,
                // Headless controller fixtures may import a deliberate small
                // raster without a Window. Production jobs always bind size.
                (None, _) => app.ui.upgrade().is_some(),
                _ => true,
            };
            let current = !viewport_stale && app.reading.as_ref().is_some_and(|state| state.version == version);
            let retry_missing = app.reading.as_ref().is_some_and(|state| state.render_again);
            if let Some(state) = app.reading.as_mut() {
                state.rendering = false;
                state.rendering_version = None;
                state.rendering_viewport = None;
                if viewport_stale && state.version == version {
                    state.version = state.version.wrapping_add(1);
                    state.requested_viewport = current_viewport;
                    state.cancel_all_predictions();
                }
            }
            if !current {
                if let Some(trace) = trace { trace.mark("reader_result_superseded"); }
                let _ = app.request_reader_render();
                return;
            }
            if let Some(episode) = app.reading.as_ref().and_then(ReadingState::episode)
                .filter(|episode| !episode.readable_at(now())) {
                app.fail_reader(reader_blocked_message(episode, now()));
                return;
            }
            match result {
                Ok(prepared) => {
                    let geometry_changed = app.reading.as_ref().is_some_and(|state|
                        state.presented_core.as_ref().is_some_and(|presented|
                            presented.settings().fit != prepared.core.settings().fit
                                || presented.settings().zoom_ratio != prepared.core.settings().zoom_ratio)
                        || state.presented_viewport.zip(rendered_viewport).is_some_and(|(before, next)| before != next));
                    if !matches!(&prepared.outcome, PreparedOutcome::Cancelled) {
                        if let Some(state) = app.reading.as_mut() { state.core = Some(prepared.core); }
                    }
                    match prepared.outcome {
                        PreparedOutcome::Ready(frame) => {
                            let dark = frame.dark_fraction;
                            let pixel_payload_bytes = trace.map(|_| frame.pixel_bytes());
                            let shared_handles = 1 + usize::from(frame.second.is_some()) + usize::from(frame.overview.is_some());
                            let measured = trace.map(|_| Span::start());
                            let retain_outgoing = app.preferences.preload > 0;
                            let epoch = app.epoch;
                            let landscape = app.options.landscape;
                            if let Some(state) = app.reading.as_mut() {
                                // Retain the outgoing single-page deferred-luma frame (N-1)
                                // inside the shared prepared-frame budget so a backward turn
                                // hits without re-decoding or copying pixels.
                                if retain_outgoing
                                    && !state.presented_strip
                                    && state.presented_viewport.is_some()
                                    && state.presented_viewport == rendered_viewport
                                    && let (Some(old_raster), Some(old_core), Some((old_proof, old_prep, old_stamp)), Some(new_core)) = (
                                        state.page_raster.take(),
                                        state.presented_core.as_ref(),
                                        state.presented_proof.take(),
                                        state.core.as_ref(),
                                    )
                                    && old_core.anchor(0) != new_core.anchor(0)
                                    && !old_core.is_transition()
                                    && !old_core.is_spread()
                                    && old_core.settings().mode == DisplayMode::Page
                                    && old_core.settings() == new_core.settings()
                                {
                                    let cached = CachedPreparedFrame {
                                        epoch,
                                        generation: state.generation,
                                        target: FrameInput::new(old_core),
                                        viewport: state.presented_viewport.unwrap(),
                                        landscape,
                                        core: old_core.clone(),
                                        frame: PreparedFrame {
                                            page: old_raster,
                                            second: None,
                                            overview: None,
                                            metadata: state.metadata,
                                            dark_fraction: state.last_dark_fraction.unwrap_or(0.0),
                                        },
                                        proof: old_proof,
                                        preparation: old_prep,
                                        source_stamp: old_stamp,
                                    };
                                    state.insert_prepared_cache(cached);
                                }
                                if frame.page.pixels.is_deferred_luma()
                                    && frame.second.is_none()
                                    && frame.overview.is_none()
                                {
                                    state.page_raster = Some(frame.page);
                                    state.page = slint::Image::default();
                                    state.presented_proof = prepared.presented_proof;
                                } else {
                                    state.page_raster = None;
                                    state.page = raster_image(frame.page);
                                    state.presented_proof = None;
                                }
                                state.second_page = frame.second.map(raster_image).unwrap_or_default();
                                state.overview = frame.overview.map(raster_image).unwrap_or_default();
                                state.metadata = frame.metadata;
                                state.presented_core = state.core.clone();
                                state.presented_viewport = rendered_viewport;
                                state.presented_strip = state.demo_strip;
                                state.missing_pages.clear();
                                state.render_again = false;
                                state.loading = false;
                                state.error = None;
                                state.performance_presented = trace;
                            }
                            app.sync_presented_reader_dithering();
                            if let (Some(trace), Some(measured)) = (trace, measured) {
                                trace.record("ui_image_import", &serde_json::json!({
                                    "elapsed": measured.finish(), "copied_bytes": 0,
                                    "pixel_payload_bytes": pixel_payload_bytes,
                                    "shared_handles": shared_handles, "worker_prepared": true,
                                }));
                            }
                            let newly_presented = app.reading.as_ref()
                                .is_some_and(|state| state.cover_presented_version != version);
                            if newly_presented {
                                app.defer_sleep_cover_for_reader_activity();
                                if let Some(state) = app.reading.as_mut() { state.cover_presented_version = version; }
                            }
                            if app.queue_reading_position().is_err() { app.toast("common_storage_error"); }
                            app.reader_turn_refresh(dark, false, geometry_changed);
                            app.report_reader_history();
                            if app.enqueue_reader_prefetch(false).is_err() { app.toast("common_source_error"); }
                        }
                        PreparedOutcome::Missing(missing) => {
                            if let Some(state) = app.reading.as_mut() { state.missing_pages = missing.clone(); }
                            if app.demo.is_some() { app.fail_reader("common_no_download"); }
                            else if app.options.offline || app.downloads.is_none() {
                                if app.options.offline {
                                    app.fail_reader("common_no_download");
                                    app.require_network("reader", "retry", "");
                                }
                            }
                            else if app.reader_acquisition_failed(&missing, false).unwrap_or(false) { app.fail_reader("common_source_error"); }
                            else if app.enqueue_reader_prefetch(false).is_err() { app.fail_reader("common_source_error"); }
                            if retry_missing { let _ = app.request_reader_render(); }
                        }
                        PreparedOutcome::Cancelled => {
                            // A cooperative cancellation is not a source failure.
                            // Any still-current target restarts only after this
                            // old worker and its actual compute work have ended.
                            if let Some(trace) = trace { trace.mark("reader_cancelled_result"); }
                            let _ = app.request_reader_render();
                            return;
                        },
                        PreparedOutcome::Failed => app.fail_reader("common_source_error"),
                    }
                }
                Err(_) => app.fail_reader("common_source_error"),
            }
            for _ in 0..MAX_QUEUED_INTENTS {
                let queued = app.reading.as_mut().filter(|state| !state.loading && !state.rendering && state.error.is_none()).and_then(|state| state.queued.pop_front());
                let Some((action, value, trace)) = queued else { break; };
                if let Some(trace) = trace { trace.mark("navigation_dequeued"); }
                if app.reader_action_traced(&action, &value, trace).is_err() { app.toast("common_error"); break; }
            }
            app.schedule_next_frame_after_present();
    }

    fn enqueue_reader_prefetch(&mut self, retry: bool) -> Result<()> {
        if self.is_suspended() || self.demo.is_some() || self.options.offline { return Ok(()); }
        if retry {
            if let Some(state) = self.reading.as_mut() { state.prefetch_retry = true; }
        }
        let Some(state) = self.reading.as_ref() else { return Ok(()); };
        if state.prefetch_held_after_sleep {
            if state.loading { self.fail_reader("dl_paused"); }
            return Ok(());
        }
        let retry = state.prefetch_retry;
        let Some(core) = state.core.as_ref() else { return Ok(()); };
        let Some(episode) = state.episode() else { return Ok(()); };
        if !episode.readable_at(now()) { self.fail_reader(reader_blocked_message(episode, now())); return Ok(()); }
        let visible = reader_visible_pages(core);
        let mut positions = visible.clone();
        let current = core.page_index();
        positions.extend(current.saturating_sub(1)..(current + self.preferences.preload.min(10) as usize + 1).min(core.page_count()));
        positions.sort_unstable(); positions.dedup();
        let mut missing = Vec::new();
        for position in positions {
            let page = &core.index().images[position];
            if self.store.page_receipt(&self.account, &state.episode_id, &core.index().revision, &page.id)?.is_none() { missing.push(position); }
        }
        if missing.is_empty() {
            if let Some(state) = self.reading.as_mut() { state.prefetch_retry = false; }
            return Ok(());
        }
        if !retry && self.reader_acquisition_failed(&missing, true)? { return Ok(()); }
        let generation = state.generation;
        let revision = core.index().revision.clone();
        let requested = missing.clone();
        let request = DownloadRequest { comic_id: state.comic_id.clone(), episode_id: state.episode_id.clone(),
            title: episode.title.clone(), comic_title: state.detail.as_ref().map_or_else(String::new, |detail| detail.comic.title.clone()),
            expected_revision: Some(core.index().revision.clone()), retain: false,
            reader_generation: Some(state.generation), page_indices: Some(missing) };
        let Some(manager) = self.downloads.as_mut() else { return Ok(()); };
        manager.set_concurrency(self.preferences.concurrency.clamp(1, 4) as usize)?;
        let record = manager.enqueue(request)?;
        if let Some(state) = self.reading.as_mut().filter(|state| state.generation == generation) {
            state.prefetch_retry = false;
            state.acquisition = Some(ReaderAcquisition { task_id: record.id, task_generation: record.generation,
                reader_generation: generation, revision, visible, requested });
        }
        Ok(())
    }

    fn reader_acquisition_failed(&self, missing: &[usize], require_all: bool) -> Result<bool> {
        let Some(state) = self.reading.as_ref() else { return Ok(false); };
        let (Some(core), Some(request)) = (state.core.as_ref(), state.acquisition.as_ref()) else { return Ok(false); };
        let Some(record) = self.store.load_download(&self.account, &request.task_id)? else { return Ok(false); };
        Ok(request.failed_for(&record, state.generation, &state.episode_id, &core.index().revision,
            &reader_visible_pages(core), missing, require_all))
    }

    pub(super) fn reader_page_ready(&mut self) -> Result<()> {
        if self.is_suspended() || self.route != "reader" { return Ok(()); }
        let waiting = self.reading.as_ref().is_some_and(|state| state.loading || state.error.is_some());
        if waiting {
            // The worker verifies visible bytes before a matching acquisition
            // failure is considered. Historical failures never hide a ready page.
            // A matching completion can race an earlier missing-file lookup.
            // Retry that missing result, but never discard an already valid frame.
            self.request_reader_render()?;
        }
        if self.reading.as_ref().is_some_and(|state| state.sheet == "grid") { self.request_reader_thumbnails()?; }
        Ok(())
    }

    pub(super) fn reader_download_dependency_changed(&mut self, event: &DownloadEvent) -> bool {
        if event.account_epoch != self.epoch { return false; }
        let Some(state) = self.reading.as_mut() else { return false; };
        let predicted_source = match &state.next_frame {
            NextFrameSlot::Preparing { key, .. } => key.source_notified(event),
            NextFrameSlot::Ready(frame) => frame.key.source_notified(event),
            NextFrameSlot::Empty => false,
        };
        if predicted_source { state.next_frame.cancel(); }
        let ahead_source = match &state.ahead_frame {
            NextFrameSlot::Preparing { key, .. } => key.source_notified(event),
            NextFrameSlot::Ready(frame) => frame.key.source_notified(event),
            NextFrameSlot::Empty => false,
        };
        if ahead_source { state.ahead_frame.cancel(); }
        state.prepared_cache.retain(|entry| !entry.source_notified(event));
        state.depends_on_download(event)
    }

    fn cancel_reader_thumbnails(&mut self) {
        if let Some(state) = self.reading.as_mut() {
            state.thumbnail_cancelled.store(true, Ordering::Release);
            state.thumbnail_version = state.thumbnail_version.wrapping_add(1);
            state.thumbnails_rendering = false;
            state.thumbnails_pending = false;
            state.thumbnails_again = false;
        }
        self.invalidate("reader-thumbnails");
    }

    fn request_reader_thumbnails(&mut self) -> Result<()> {
        if self.is_suspended() { return Ok(()); }
        let per_page = if self.is_scribe() { 15 } else { 12 };
        let Some(state) = self.reading.as_ref() else { return Ok(()); };
        let Some(index) = state.original_index.clone() else { return Ok(()); };
        let generation = state.generation;
        let page = state.grid_page;
        let start = (page - 1) * per_page;
        let end = (start + per_page).min(index.images.len());
        let current = if state.demo_strip { state.paged_anchor.as_ref().map_or(0, |anchor| anchor.page_index) }
            else { state.core.as_ref().map_or(0, ReaderCore::page_index) };
        // A pending preference must not put raw thumbnails beside a retained
        // software page, or software thumbnails beside an active raw page.
        let (dither, hardware_dither, spatial_dither) = state.thumbnail_dithering();
        let demo_uncached = self.demo.is_some() && !self.options.offline;
        let columns = if self.is_scribe() { 5 } else { 4 };
        let mut logical = self.platform.logical_viewport_size();
        if self.options.landscape { logical = (logical.1, logical.0); }
        let mut scale = self.platform.scale_factor();
        if let Some(ui) = self.ui.upgrade() {
            let size = ui.window().size();
            let actual_scale = ui.window().scale_factor();
            if size.width > 0 && size.height > 0 && actual_scale.is_finite() && actual_scale > 0.0 {
                logical = ((size.width as f32 / actual_scale).round() as u32,
                    (size.height as f32 / actual_scale).round() as u32);
                scale = actual_scale;
            }
        }
        let edge = if self.is_scribe() { 48 } else { 24 };
        let width = logical.0.saturating_sub(2 * edge + (columns - 1) * 14) / columns;
        let caption = if self.is_scribe() { 24 } else { 22 };
        let bar = if self.is_scribe() { 64 } else { 56 };
        let status = if self.is_scribe() { 32 } else { 28 };
        let thumb_height = (logical.1.saturating_sub(status + 2 * bar + 52) / 3).saturating_sub(caption + 4)
            .max(48).min(if self.is_scribe() { 180 } else { 118 });
        let size = (((width.saturating_sub(8)) as f32 * scale).round() as u32,
            (thumb_height.saturating_sub(8) as f32 * scale).round() as u32);
        let plan = ThumbnailPlan { revision: index.revision.clone(), start, end, size, dither,
            hardware_dither, spatial_dither, raster_version: READER_RASTER_VERSION };
        let replace = state.thumbnail_plan.as_ref() != Some(&plan);
        if replace {
            self.cancel_reader_thumbnails();
            if let Some(state) = self.reading.as_mut() {
                state.thumbnail_plan = Some(plan);
                state.thumbnail_proofs.clear();
                state.thumbnails = (start..end).map(|position| ReaderThumbnail { page: position as i32 + 1,
                    picture: slint::Image::default(), label: i18n::format("read_thumbnail_loading", &[("page", (position + 1).to_string())]).into(),
                    cached: false, current: position == current }).collect();
            }
        }
        if let Some(state) = self.reading.as_mut() {
            for item in &mut state.thumbnails {
                item.current = item.page == current as i32 + 1;
                if item.cached {
                    let label = if item.current { format!("{} · {}", item.page, i18n::text("read_current")) }
                        else { item.page.to_string() };
                    item.label = label.into();
                }
            }
            if state.thumbnails_rendering { state.thumbnails_again = true; return Ok(()); }
        }
        let Some(state) = self.reading.as_ref() else { return Ok(()); };
        let requested = state.thumbnails.iter()
            .map(|item| item.page.saturating_sub(1) as usize).collect::<Vec<_>>();
        if requested.is_empty() { return Ok(()); }
        let Some(mut files) = self.reader_files(state) else { return Ok(()); };
        if let ReaderFiles::Demo { strip_active, .. } = &mut files { *strip_active = false; }
        let version = state.thumbnail_version.wrapping_add(1);
        let proofs = state.thumbnail_proofs.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        if let Some(state) = self.reading.as_mut() {
            state.thumbnail_version = version;
            state.thumbnail_cancelled = cancelled.clone();
            state.thumbnails_rendering = true;
            state.thumbnails_pending = true;
            state.thumbnails_again = false;
        }
        self.background("reader-thumbnails", move || {
            let mut result = Vec::new();
            let mut prepared = BTreeMap::<String, Arc<Raster>>::new();
            if cancelled.load(Ordering::Acquire) { return Ok(result); }
            let mut core = ReaderCore::new(index.clone(), ReaderSettings { dither, hardware_dither, spatial_dither,
                landscape_spread: false, ..Default::default() })?;
            for position in requested {
                if cancelled.load(Ordering::Acquire) { break; }
                if demo_uncached && position >= 30 {
                    result.push(PreparedThumbnail { page: position, raster: None, proof: None, unchanged: false, failed: false });
                    continue;
                }
                let source = match files.source(&index, position, proofs.get(&position), &cancelled) {
                    Ok(Some(Some(source))) => source,
                    Ok(Some(None)) => {
                        result.push(PreparedThumbnail { page: position, raster: None,
                            proof: proofs.get(&position).cloned(), unchanged: true, failed: false });
                        continue;
                    },
                    outcome => {
                        result.push(PreparedThumbnail { page: position, raster: None, proof: None,
                            unchanged: false, failed: outcome.is_err() });
                        continue;
                    },
                };
                if cancelled.load(Ordering::Acquire) { break; }
                let proof = source.proof().clone();
                let raster = if let Some(raster) = prepared.get(proof.sha256()) { raster.clone() }
                    else {
                        core.set_page(position)?;
                        let Some(frame) = core.render_validated_source_luma_cancellable(&source,
                            Viewport::new(size.0, size.1), &cancelled, None)? else { break; };
                        if cancelled.load(Ordering::Acquire) { break; }
                        drop(source);
                        let Some(raster) = prepare_raster(raw_raster(frame), &cancelled)? else { break; };
                        let raster = Arc::new(raster);
                        prepared.insert(proof.sha256().to_owned(), raster.clone());
                        raster
                    };
                result.push(PreparedThumbnail { page: position, raster: Some(raster), proof: Some(proof), unchanged: false, failed: false });
            }
            if cancelled.load(Ordering::Acquire) { result.clear(); }
            Ok(result)
        }, move |app, result| {
            if !app.reader_is_current(generation) { return; }
            let same = app.reading.as_ref().is_some_and(|state| state.thumbnail_version == version && state.grid_page == page);
            if !same { return; }
            let repeat = app.reading.as_ref().is_some_and(|state| state.thumbnails_again);
            if let Some(state) = app.reading.as_mut() { state.thumbnails_rendering = false; }
                if let Ok(items) = result {
                    let failed = items.iter().any(|item| item.failed);
                    let mut pictures = BTreeMap::<usize, slint::Image>::new();
                    let thumbnails = items.into_iter().map(|item| {
                        if item.unchanged { return (item.page, item.proof, None); }
                        let cached = item.raster.is_some();
                        let label = if item.failed { format!("{} · {}", item.page + 1, i18n::text("read_unknown")) }
                            else if item.page == current { format!("{} · {}", item.page + 1, i18n::text("read_current")) }
                            else if !cached { format!("{} · {}", item.page + 1, i18n::text("read_not_cached")) } else { (item.page + 1).to_string() };
                        let picture = item.raster.map(|raster| {
                            let key = Arc::as_ptr(&raster) as usize;
                            pictures.entry(key).or_insert_with(|| raster_image_ref(&raster)).clone()
                        }).unwrap_or_default();
                        let thumbnail = ReaderThumbnail { page: (item.page + 1) as i32, picture,
                            label: label.into(), cached, current: item.page == current };
                        (item.page, item.proof, Some(thumbnail))
                    }).collect::<Vec<_>>();
                    if let Some(state) = app.reading.as_mut() {
                        for (page, proof, item) in thumbnails {
                            if let Some(proof) = proof { state.thumbnail_proofs.insert(page, proof); }
                            else { state.thumbnail_proofs.remove(&page); }
                            if let Some(item) = item {
                                if let Some(row) = state.thumbnails.iter_mut().find(|row| row.page == item.page) { *row = item; }
                            }
                        }
                        state.thumbnails_pending = false;
                    }
                    if failed { app.toast("read_overview_error"); }
                } else {
                    if let Some(state) = app.reading.as_mut() {
                        state.thumbnails_pending = false;
                        for item in &mut state.thumbnails {
                            if !item.cached { item.label = format!("{} · {}", item.page, i18n::text("read_unknown")).into(); }
                        }
                    }
                    app.toast("read_overview_error");
                }
            if repeat && app.reading.as_ref().is_some_and(|state| state.sheet == "grid") { let _ = app.request_reader_thumbnails(); }
        });
        Ok(())
    }

    fn current_reader_checkpoint(&self) -> Option<super::reader_checkpoint::ReaderCheckpoint> {
        let state = self.reading.as_ref()?;
        let (anchor, demo_strip) = state.displayed_anchor(now())?;
        Some(super::reader_checkpoint::ReaderCheckpoint { account: self.account.clone(), epoch: self.epoch,
            comic_id: state.comic_id.clone(), episode_id: state.episode_id.clone(), anchor, demo_strip })
    }

    fn queue_reading_position(&mut self) -> Result<()> {
        if let Some(checkpoint) = self.current_reader_checkpoint() {
            if !checkpoint.demo_strip {
                if let Some(state) = self.reading.as_mut() { state.paged_anchor = Some(checkpoint.anchor.clone()); }
            }
            self.lifecycle.reader_checkpoints.submit_latest(checkpoint)?;
        }
        self.lifecycle.reader_checkpoints.drive(&self.handle, self.store.path(), Instant::now())
    }

    pub(super) fn save_reading_position(&mut self) -> Result<()> {
        let current = self.current_reader_checkpoint();
        self.lifecycle.reader_checkpoints.flush(&self.store, current)
    }

    pub(super) fn flush_reader_checkpoints(&mut self) -> Result<()> { self.save_reading_position() }

    pub(super) fn retire_reader_checkpoints(&mut self) { self.lifecycle.reader_checkpoints.retire(); }

    pub(super) fn tick_reader_checkpoints(&mut self) {
        if self.is_suspended() || self.quitting { return; }
        if let Err(error) = self.lifecycle.reader_checkpoints.drive(&self.handle, self.store.path(), Instant::now()) {
            eprintln!("bilicomics: reader progress checkpoint warning: {error:#}");
            self.toast("common_storage_error");
        }
        if let (Some(state), Some(ui)) = (self.reading.as_ref(), self.ui.upgrade()) {
            let view = ui.global::<ReaderModel>();
            let feedback = state.preparation_feedback_due();
            if view.get_preparing_feedback() != feedback {
                view.set_preparing_feedback(feedback);
                // The 600ms boundary may be crossed after the tick's initial
                // scene snapshot. Route this newly visible gray overlay before
                // returning control to the renderer.
                self.sync_presented_reader_dithering();
            }
        }
    }

    pub(super) fn reader_sleep_checkpoint(&self) -> Option<(String, String, ReadingAnchor, bool)> {
        let checkpoint = self.current_reader_checkpoint()
            .or_else(|| self.lifecycle.reader_checkpoints.pending_checkpoint().cloned())?;
        Some((checkpoint.comic_id, checkpoint.episode_id, checkpoint.anchor, checkpoint.demo_strip))
    }

    fn report_reader_history(&mut self) {
        if self.is_suspended() || self.demo.is_some() || self.options.offline { return; }
        let Some(state) = self.reading.as_mut() else { return; };
        if state.history_sent { return; }
        let Ok(client) = self.client.bound_to_account(&self.account) else { return; };
        state.history_sent = true;
        let comic = state.comic_id.clone();
        let episode = state.episode_id.clone();
        self.source_job("reader-history", async move { client.add_history(&comic, &episode).await }, |app, result| {
            if let Err(error) = result { app.source_failure(&error); }
        });
    }

    fn reader_turn_refresh(&mut self, dark_fraction: f32, transition: bool, geometry_changed: bool) {
        self.sync_presented_reader_dithering();
        let scene = self.platform.reader_refresh_scene();
        let Some(state) = self.reading.as_mut() else { return; };
        let fast_mode = state.presented_core.as_ref().is_some_and(|core| core.settings().fast_mode);
        let spread = state.core.as_ref().is_some_and(ReaderCore::is_spread);
        let first = state.last_dark_fraction.is_none();
        // These conservative thresholds are image heuristics, not panel acceptance results.
        let smart_full = !fast_mode && state.saved.every == "smart" && state.last_dark_fraction.is_some_and(|previous|
            dark_fraction > 0.30 && previous <= 0.30 || (dark_fraction - previous).abs() > 0.35);
        state.last_dark_fraction = Some(dark_fraction);
        if let Some(trace) = state.performance_presented {
            trace.record("reader_refresh_requested", &serde_json::json!({
                "geometry_replacement": geometry_changed, "first": first,
                "spread": spread, "smart_full": smart_full, "transition": transition,
                "fast_mode": fast_mode, "reader_refresh_scene": reader_refresh_scene_name(scene),
            }));
        }
        if fast_mode {
            if scene == ReaderRefreshScene::FastContent {
                let reason = if geometry_changed || first || spread { RefreshReason::ReaderGeometry }
                    else { RefreshReason::ReaderTurn };
                let _ = self.platform.request_refresh(reason);
            } else if !self.is_suspended() && !self.sleep_screen.active {
                let _ = self.platform.submit_refresh(RefreshPlan { kind: RefreshKind::Ui, rect: None });
            }
            return;
        }
        if geometry_changed {
            let _ = self.platform.request_refresh(RefreshReason::ReaderGeometry);
        } else if spread || first || smart_full || transition {
            let _ = self.platform.submit_refresh(RefreshPlan { kind: RefreshKind::Full, rect: None });
        } else { let _ = self.platform.request_refresh(RefreshReason::ReaderTurn); }
    }

    fn reader_overlay_refresh(&mut self, opened: bool) {
        self.sync_presented_reader_dithering();
        let (mut width, mut height) = self.platform.logical_viewport_size();
        if self.options.landscape { std::mem::swap(&mut width, &mut height); }
        let rect = RefreshRect { x: 0, y: 0, width, height };
        match self.platform.reader_refresh_scene() {
            ReaderRefreshScene::FastContent => {
                let _ = self.platform.request_refresh(RefreshReason::ReaderGeometry);
                return;
            }
            ReaderRefreshScene::FastOverlay => {
                let _ = self.platform.submit_refresh(RefreshPlan { kind: RefreshKind::Ui, rect: Some(rect) });
                return;
            }
            ReaderRefreshScene::Normal => {}
        }
        let _ = self.platform.request_refresh(if opened { RefreshReason::OverlayOpened(rect) } else { RefreshReason::OverlayClosed(rect) });
    }

    fn query_reader_lights(&mut self) {
        if self.is_suspended() || self.demo.is_some() { return; }
        let Some((generation, version)) = self.reading.as_ref().filter(|state| !state.light_busy).map(|state| (state.generation, state.light_version)) else { return; };
        let platform = self.platform.clone();
        self.background("reader-light-read", move || {
            let capabilities = platform.capabilities();
            Ok((capabilities.brightness.then(|| platform.brightness().ok()).flatten(), capabilities.warmth.then(|| platform.warmth().ok()).flatten()))
        }, move |app, result| {
            if !app.reader_is_current(generation) { return; }
            if let (Some(state), Ok((brightness, warmth))) = (app.reading.as_mut(), result) {
                if state.light_version == version && !state.light_busy { state.brightness = brightness; state.warmth = warmth; }
            }
        });
    }

    fn change_reader_light(&mut self, kind: &str, value: &str) {
        if self.is_suspended() { return; }
        let Some(state) = self.reading.as_ref() else { return; };
        if state.light_busy { return; }
        let Some(current) = (if kind == "brightness" { state.brightness } else { state.warmth }) else { return; };
        let target = if value == "+1" {
            (i16::from(current) + 1).clamp(0, 24) as u8
        } else if value == "-1" {
            (i16::from(current) - 1).clamp(0, 24) as u8
        } else if let Ok(explicit) = value.parse::<i16>() {
            explicit.clamp(0, 24) as u8
        } else {
            return;
        };
        let generation = state.generation;
        let brightness = kind == "brightness";
        if self.demo.is_some() {
            if let Some(state) = self.reading.as_mut() { if brightness { state.brightness = Some(target); } else { state.warmth = Some(target); } }
            return;
        }
        if let Some(state) = self.reading.as_mut() { state.light_busy = true; state.light_version = state.light_version.wrapping_add(1); }
        let platform = self.platform.clone();
        self.background("reader-light-write", move || {
            if brightness { platform.set_brightness(target)?; Ok(platform.brightness()?) }
            else { platform.set_warmth(target)?; Ok(platform.warmth()?) }
        }, move |app, result| {
            if !app.reader_is_current(generation) { return; }
            if let Some(state) = app.reading.as_mut() { state.light_busy = false; }
            match result {
                Ok(value) => { if let Some(state) = app.reading.as_mut() { if brightness { state.brightness = Some(value); } else { state.warmth = Some(value); } } }
                Err(_) => app.toast("common_not_supported"),
            }
        });
    }

    fn reader_cache_label(&self, state: &ReadingState) -> String {
        let current_ready = !state.loading && state.error.is_none() && state.metadata.focus_width > 0.0;
        if !current_ready { return i18n::text(if self.options.offline { "read_offline_cache_loading" } else { "read_cache_loading" }); }
        let Some(index) = state.original_index.as_ref() else { return i18n::text("read_local_page_cached"); };
        let total = index.images.len() as u32;
        let visible = state.core.as_ref().map_or(1, |core| reader_visible_pages(core).len() as u32).max(1).min(total);
        let inventory = if self.demo.is_some() {
            state.episode().map(|episode| {
                let complete = episode.extra["downloaded"].as_bool().unwrap_or(false);
                let present = if complete { total } else { episode.extra["downloaded_pages"].as_u64().unwrap_or(0).min(u64::from(total)) as u32 };
                (present, total, complete)
            })
        } else { self.reader_local_inventory_for_revision(&state.episode_id, &index.revision) }
            .filter(|(present, known_total, _)| *known_total == total && *present <= total);
        if self.options.offline {
            if inventory.is_some_and(|(present, known_total, complete)| complete && present == known_total) {
                return i18n::text("read_offline_reading");
            }
            return inventory.map(|(present, total, _)| i18n::format("read_offline_cache_count", &[
                ("present", present.max(visible).to_string()), ("total", total.to_string())]))
                .unwrap_or_else(|| i18n::text("read_offline_page_cached"));
        }
        if self.online {
            if self.demo.is_some() && !state.demo_strip {
                if let (Some((present, _, _)), Some(core)) = (inventory, state.core.as_ref()) {
                    let ahead = present.saturating_sub(core.page_index() as u32 + 1).min(self.preferences.preload.min(10));
                    if ahead > 0 { return i18n::format("read_online_ahead_cached", &[("count", ahead.to_string())]); }
                }
            }
            return inventory.map(|(present, total, _)| i18n::format("read_online_cache_count", &[
                ("present", present.max(visible).to_string()), ("total", total.to_string())]))
                .unwrap_or_else(|| i18n::text("read_online_page_cached"));
        }
        inventory.map(|(present, total, _)| i18n::format("read_local_cache_count", &[
            ("present", present.max(visible).to_string()), ("total", total.to_string())]))
            .unwrap_or_else(|| i18n::text("read_local_page_cached"))
    }

    pub(super) fn refresh_reader_view(&mut self, ui: &AppWindow) -> Result<()> {
        if self.is_suspended() { return Ok(()); }
        if self.direct_reader_frame_eligible().is_some() {
            let Some(state) = self.reading.as_ref() else { return Ok(()); };
            let view = ui.global::<ReaderModel>();
            let core = state.visible_core();
            let page = core.map_or(1, |core| core.page_index() + 1);
            let count = core.map_or_else(|| state.pending_index.as_ref().map_or(1, |index| index.images.len()), ReaderCore::page_count);
            view.set_page_index(page as i32);
            view.set_page_count(count as i32);
            view.set_seek_index(page as i32);
            view.set_seek_count(count as i32);
            view.set_presented_fast_mode(state.displayed_dither_settings().is_some_and(|settings| settings.fast_mode));
            view.set_presented_cpu_dither(state.displayed_dither_settings().is_some_and(|settings|
                !settings.fast_mode && settings.spatial_dither.is_some()));
            view.set_spread_active(false);
            view.set_menu(false);
            view.set_guidance(false);
            view.set_transition(false);
            view.set_loading(false);
            view.set_retain_page(state.retain_frame_during_preparation());
            view.set_preparing_feedback(false);
            view.set_failed(false);
            if let Some(trace) = state.performance_presented.filter(|trace| state.performance_model_id != Some(trace.id())) {
                self.platform.set_reader_performance_operation(Some(trace.id()));
                trace.record("reader_model_published", &serde_json::json!({
                    "generation": state.generation, "version": state.version,
                    "target": state.core.as_ref().map(reader_trace_geometry),
                    "presented": state.presented_core.as_ref().map(reader_trace_geometry),
                }));
                if let Some(state) = self.reading.as_mut() { state.performance_model_id = Some(trace.id()); }
            }
            if let Some(state) = self.reading.as_mut() {
                state.reader_view_deferred = true;
            }
            return Ok(());
        }
        self.sync_presented_reader_dithering();
        if self.is_suspended() { return Ok(()); }
        if let Some(state) = self.reading.as_mut() {
            state.reader_view_deferred = false;
        }
        let capacity = self.chapter_page_capacity();
        let directory = self.reading.as_ref().filter(|state| state.sheet == "toc")
            .map(|state| self.reader_directory_page(state, capacity)).transpose()?;
        if let (Some(state), Some(directory)) = (self.reading.as_mut(), directory.as_ref()) {
            state.directory.page = directory.page;
            state.directory.pages = directory.pages;
            state.directory.capacity = directory.capacity;
        }
        let Some(state) = self.reading.as_ref() else { return Ok(()); };
        let view = ui.global::<ReaderModel>();
        let core = if state.loading && !state.retain_frame_during_preparation() {
            state.core.as_ref()
        } else { state.visible_core() };
        let mode = core.map_or(state.saved.mode.as_str(), |core| match core.settings().mode { DisplayMode::Page => "page", DisplayMode::Panel => "panel", DisplayMode::Strip => "strip" });
        let page = core.map_or(1, |core| core.page_index() + 1);
        let count = core.map_or_else(|| state.pending_index.as_ref().map_or(1, |index| index.images.len()), ReaderCore::page_count);
        let transition = core.is_some_and(ReaderCore::is_transition);
        let expired = state.episode().is_some_and(|episode| !episode.readable_at(now()));
        let crop_index = core.map_or(0, ReaderCore::crop_index);
        let crop_count = core.map_or(1, ReaderCore::crop_count).max(1);
        let episode_title = state.episode().map(|episode| reader_episode_title(episode)).unwrap_or_default();
        let title = state.detail.as_ref().map_or_else(String::new, |detail| detail.comic.title.clone());
        let progress = if mode == "strip" { format!("{}{} / {}{}", i18n::text("read_page_prefix"), crop_index + 1, crop_count, i18n::text("read_screen_suffix")) }
            else if mode == "panel" { i18n::format("read_panel_progress", &[("page", page.to_string()), ("total", count.to_string()), ("panel", (crop_index + 1).to_string())]) }
            else { format!("{page} / {count}") };
        view.set_page(state.page.clone());
        view.set_second_page(state.second_page.clone());
        view.set_overview_image(state.overview.clone());
        view.set_page_index(page as i32);
        view.set_page_count(count as i32);
        view.set_seek_index(if mode == "strip" { crop_index + 1 } else { page } as i32);
        view.set_seek_count(if mode == "strip" { crop_count } else { count } as i32);
        view.set_left_page_index(state.metadata.left_page);
        view.set_right_page_index(state.metadata.right_page);
        let mut visible = [state.metadata.left_page, state.metadata.right_page].into_iter().filter(|page| *page >= 1 && (*page as usize) <= count).collect::<Vec<_>>();
        visible.sort_unstable();
        let pair = match visible.as_slice() { [first, last] => format!("{first}–{last}"), [first] => first.to_string(), _ => page.to_string() };
        view.set_spread_label(format!("{pair} / {count}").into());
        view.set_comic_title(title.into());
        view.set_episode_title(episode_title.into());
        view.set_return_label(self.destination_label(&self.reader_origin).into());
        if state.menu && state.sheet != "toc" {
            let download_state = state.episode().map_or("unavailable", |episode| {
                if self.reader_episode_downloaded(episode) { "downloaded" }
                else if self.episode_download_queued(&episode.id) { "queued" }
                else if episode.readable_at(now()) { "" }
                else { "unavailable" }
            });
            view.set_download_state(download_state.into());
        }
        view.set_transition_episode_title(state.episode().map(reader_episode_summary).unwrap_or_default().into());
        view.set_progress_label(progress.into());
        view.set_cache_label(self.reader_cache_label(state).into());
        view.set_clock(ui.global::<ShellModel>().get_clock());
        let battery = ui.global::<ShellModel>().get_battery();
        view.set_battery_label(if battery.is_empty() || battery == "--%" { tr("read_unknown") } else { battery });
        view.set_network_label(if ui.global::<ShellModel>().get_network().is_empty() { tr("read_unknown") } else { ui.global::<ShellModel>().get_network() });
        view.set_connected(self.online && !self.options.offline);
        view.set_mode(mode.into());
        view.set_fit(FitMode::parse(&state.saved.fit).unwrap_or(FitMode::Page).as_str().into());
        view.set_direction(state.saved.direction.clone().into());
        view.set_refresh_policy(state.saved.every.clone().into());
        view.set_refresh_mode(normalized_refresh_mode(&state.saved.refresh_mode).into());
        view.set_refresh_mode_note(i18n::text(if normalized_refresh_mode(&state.saved.refresh_mode) == "fast" {
            "refresh_mode_fast_note"
        } else { "refresh_mode_normal_note" }).into());
        view.set_presented_fast_mode(state.displayed_dither_settings().is_some_and(|settings| settings.fast_mode));
        view.set_presented_cpu_dither(state.displayed_dither_settings().is_some_and(|settings|
            !settings.fast_mode && settings.spatial_dither.is_some()));
        view.set_landscape_layout(state.saved.landscape.clone().into());
        view.set_landscape(self.options.landscape);
        view.set_spread_active(core.is_some_and(ReaderCore::is_spread));
        view.set_landscape_subtitle(i18n::format(if core.is_some_and(ReaderCore::is_spread) { "read_landscape_spread_description" } else { "read_landscape_single_description" }, &[
            ("direction", i18n::text(if state.saved.direction == "rtl" { "read_rtl" } else { "read_ltr" })),
            ("cover", i18n::text(if state.saved.cover_alone { "read_cover_alone" } else { "read_cover_with_first" })),
        ]).into());
        view.set_menu(state.menu);
        view.set_sheet(state.sheet.clone().into());
        view.set_guidance(state.guidance && !state.loading && state.error.is_none());
        view.set_transition(transition);
        view.set_loading(state.loading && !transition && !expired);
        view.set_retain_page(!expired && state.retain_frame_during_preparation());
        view.set_preparing_feedback(!expired && state.preparation_feedback_due());
        view.set_failed(expired || state.error.is_some() && !state.loading);
        view.set_error_message(if expired { state.episode().map(|episode| tr(reader_blocked_message(episode, now()))).unwrap_or_else(|| tr("common_unknown")) } else { state.error.clone().unwrap_or_default().into() });
        view.set_retry_label(if state.pending_index.is_some() { tr("read_open_updated_version") } else { "".into() });
        view.set_offline(self.options.offline);
        view.set_show_footer(state.saved.footer);
        view.set_dither(state.saved.dither);
        view.set_dither_method(normalized_dither_method(&state.saved.dither_method).into());
        view.set_cover_alone(state.saved.cover_alone);
        view.set_zoom_available(false);
        view.set_dither_note(reader_dither_note(&state.saved, state.displayed_dither_settings(),
            self.platform.hardware_y4_available()).into());
        view.set_panel_index((crop_index + 1) as i32);
        view.set_panel_count(crop_count as i32);
        view.set_strip_screen((crop_index + 1) as i32);
        view.set_strip_count(crop_count as i32);
        view.set_overlap(state.metadata.overlap);
        view.set_viewport_ratio(state.metadata.ratio.max(0.05));
        view.set_focus_x(state.metadata.focus_x);
        view.set_focus_y(state.metadata.focus_y);
        view.set_focus_width(state.metadata.focus_width);
        view.set_focus_height(state.metadata.focus_height);
        view.set_brightness(state.brightness.unwrap_or_default().into());
        view.set_warmth(state.warmth.unwrap_or_default().into());
        let capabilities = self.platform.capabilities();
        view.set_brightness_available(state.brightness.is_some() && (self.demo.is_some() || capabilities.brightness));
        view.set_warmth_available(state.warmth.is_some() && (self.demo.is_some() || capabilities.warmth));
        view.set_light_busy(state.light_busy);
        view.set_grid_page(state.grid_page as i32);
        view.set_grid_pages(state.original_index.as_ref().map_or(1, |index| index.images.len().div_ceil(if self.is_scribe() { 15 } else { 12 }).max(1)) as i32);
        sync_reader_rows(&state.thumbnail_model, &state.thumbnails, same_reader_thumbnail);
        let thumbnails: ModelRc<ReaderThumbnail> = state.thumbnail_model.clone().into();
        if view.get_thumbnails() != thumbnails { view.set_thumbnails(thumbnails); }
        view.set_thumbnails_loading(state.thumbnails_pending);
        let next = state.next_episode();
        view.set_next_available(next.is_some_and(|episode| episode.readable_at(now()) || episode.access == EpisodeAccess::Locked));
        view.set_next_locked(next.is_some_and(|episode| episode.access == EpisodeAccess::Locked));
        view.set_next_title(next.map(reader_episode_summary).unwrap_or_else(|| i18n::text("read_no_next_episode")).into());
        view.set_next_note(next.map(|episode| reader_next_note(episode, now(), self.demo.is_some())).unwrap_or_else(|| i18n::text("read_latest_episode")).into());
        view.set_continue_label(next.map(|episode| i18n::format("read_continue_episode_number", &[("order", display_order(episode.order))])).unwrap_or_else(|| i18n::text("read_no_next_episode")).into());
        view.set_next_price(next.and_then(|episode| episode.pay_gold).map(|amount| i18n::format("read_coin_price", &[("amount", display_order(amount))])).unwrap_or_else(|| i18n::text("read_unknown")).into());
        let (balance, coupons) = self.account_wallet_labels();
        view.set_wallet_label(if balance.replace(',', "").parse::<f64>().is_ok() { i18n::format("read_coin_price", &[("amount", balance)]).into() } else { balance.into() });
        view.set_coupon_label(if coupons.replace(',', "").parse::<f64>().is_ok() { i18n::format("read_coupon_quantity", &[("amount", coupons)]).into() } else { coupons.into() });
        let chapter_book = directory.as_ref().map(|directory| (
            state.episode_id.clone(), core.map(|_| (page, count)), directory.page,
            state.directory.filter.clone(), state.directory.descending,
        ));
        let (chapters, catalog_chapters) = directory
            .map(|directory| (directory.rows, directory.catalog_rows))
            .unwrap_or_default();
        view.set_chapter_count(state.detail.as_ref().map_or(0, |detail| detail.episodes.len().min(i32::MAX as usize)) as i32);
        view.set_chapter_page(state.directory.page as i32);
        view.set_chapter_pages(state.directory.pages as i32);
        view.set_chapter_filter(state.directory.filter.clone().into());
        view.set_chapter_descending(state.directory.descending);
        view.set_chapter_capacity(capacity as i32);
        sync_reader_rows(&state.chapter_model, &chapters, PartialEq::eq);
        let chapters: ModelRc<ReaderChapter> = state.chapter_model.clone().into();
        if view.get_chapters() != chapters { view.set_chapters(chapters); }
        sync_reader_rows(&state.catalog_chapter_model, &catalog_chapters, PartialEq::eq);
        let catalog_chapters: ModelRc<ComicChapterItem> = state.catalog_chapter_model.clone().into();
        if view.get_catalog_chapters() != catalog_chapters { view.set_catalog_chapters(catalog_chapters); }
        if let Some(trace) = state.performance_presented.filter(|trace| state.performance_model_id != Some(trace.id())) {
            self.platform.set_reader_performance_operation(Some(trace.id()));
            trace.record("reader_model_published", &serde_json::json!({
                "generation": state.generation, "version": state.version,
                "target": state.core.as_ref().map(reader_trace_geometry),
                "presented": state.presented_core.as_ref().map(reader_trace_geometry),
            }));
            if let Some(state) = self.reading.as_mut() { state.performance_model_id = Some(trace.id()); }
        }
        if let Some((current, position, page, filter, descending)) = chapter_book {
            self.refresh_chapter_book(ui, Some(&current), position, Some((page, &filter, descending)))?;
        }
        // Reconcile after all model setters too: preparing feedback can become
        // due during view construction, while clear/loading changes must be
        // completely published before a later render consumes the scene.
        self.sync_presented_reader_dithering();
        Ok(())
    }

    pub(super) fn reader_sleep_lease(&self) -> Option<ReaderSleepLease> {
        let state = self.reading.as_ref().filter(|state| self.route == "reader" && !state.cancelled.load(Ordering::Acquire))?;
        let index = state.original_index.as_ref()?;
        let request = state.acquisition.as_ref().filter(|request| request.reader_generation == state.generation && request.revision == index.revision);
        Some(ReaderSleepLease { generation: state.generation, episode_id: state.episode_id.clone(), revision: index.revision.clone(),
            task_id: request.map(|request| request.task_id.clone()), task_generation: request.map(|request| request.task_generation) })
    }

    pub(super) fn hold_reader_prefetch_after_sleep(&mut self, held: bool) {
        if let Some(state) = self.reading.as_mut() { state.prefetch_held_after_sleep = held; }
    }

    pub(super) fn reader_task_resumed(&mut self, record: &DownloadRecord) {
        if let Some(state) = self.reading.as_mut().filter(|state| state.episode_id == record.episode_id) {
            if let Some(request) = state.acquisition.as_mut().filter(|request| request.task_id == record.id && request.revision == record.revision) {
                request.task_generation = record.generation;
                state.prefetch_held_after_sleep = false;
            }
        }
    }

    /// Retire work for an undisplayed target without discarding the live frame.
    /// This gate performs no storage access and leaves initial loading intact.
    pub(super) fn retain_reader_frame_for_sleep(&mut self) {
        self.platform.set_reader_performance_operation(None);
        // Sleep does not drain the UI mailbox. Retire any completed speculative
        // pixels there while the actual worker retains its own compute lease.
        self.retire_next_frame();
        crate::reader::resources::clear_pixel_buffer_pool();
        let Some(state) = self.reading.as_mut() else { return; };
        state.performance_model_id = None;
        let pending = state.rendering || state.loading || state.render_again || state.render_after_sleep
            || !state.queued.is_empty()
            || state.presented_core.as_ref().is_some_and(|presented| state.core.as_ref().is_some_and(|core|
                core.anchor(0) != presented.anchor(0) || core.settings() != presented.settings()))
            || state.demo_strip != state.presented_strip;
        for (_, _, trace) in state.queued.drain(..) {
            if let Some(trace) = trace { trace.mark("navigation_cancelled_for_sleep"); }
        }
        if !pending { return; }
        let Some(mut retained) = state.presented_core.clone() else { return; };
        let settings = state.core.as_ref().map(|core| core.settings().clone())
            .unwrap_or_else(|| retained.settings().clone());
        let reflow = settings != *retained.settings() || state.demo_strip != state.presented_strip;
        // Settings came from a valid live core. Keeping the old frame is safer
        // than replacing its source position if an internal settings invariant
        // cannot be preserved.
        if retained.update_settings(settings).is_err() { return; }
        retained.set_landscape(self.options.landscape);
        if let Some(trace) = state.performance_request.take() {
            trace.mark("request_cancelled_for_sleep");
        }
        state.render_cancelled.store(true, Ordering::Release);
        state.version = state.version.wrapping_add(1);
        state.core = Some(retained);
        state.demo_strip = state.presented_strip;
        state.rendering = false;
        state.rendering_version = None;
        state.rendering_viewport = None;
        state.render_again = false;
        state.render_after_sleep |= reflow;
        state.render_started = None;
        state.loading = false;
        state.error = None;
        state.missing_pages.clear();
        self.invalidate("reader-render");
    }

    pub(super) fn resume_reader_from_memory(&mut self) -> Result<()> {
        if self.is_suspended() { return Ok(()); }
        let reflow = self.reading.as_ref().filter(|state| state.render_after_sleep)
            .and_then(|state| state.core.as_ref().map(|core| core.settings().clone()));
        if let Some(settings) = reflow {
            if let Some(state) = self.reading.as_mut() { state.render_after_sleep = false; }
            if self.demo.is_some() {
                let strip = self.reading.as_ref().is_some_and(|state| state.saved.mode == "strip");
                self.switch_demo_strip(strip)?;
            }
            if let Some(core) = self.reading.as_mut().and_then(|state| state.core.as_mut()) {
                core.update_settings(settings)?;
                core.set_landscape(self.options.landscape);
            }
            self.request_reader_render()?;
        }
        if let Some(ui) = self.ui.upgrade() { self.refresh_reader_view(&ui)?; }
        self.request_next_frame();
        Ok(())
    }

    /// Inspect live UI references and cache accounting, including after reader close.
    pub fn reader_resource_snapshot(&self) -> serde_json::Value {
        let usage = crate::reader::ReaderResources::shared().cache_usage();
        let processed = crate::reader::ReaderResources::shared().processed_cache_usage();
        let mut snapshot = serde_json::json!({
            "reader_active": self.reading.is_some(),
            "reader_generation": self.reading.as_ref().map(|state| state.generation),
            "page_size": null, "second_page_size": null, "overview_image_size": null,
            "thumbnails_count": null, "chapters_count": null,
            "source_cache_bytes": usage.retained_bytes, "source_cache_budget": usage.byte_budget,
            "source_cache_entries": usage.entries,
            "processed_source_cache_bytes": processed.retained_bytes,
            "processed_source_cache_budget": processed.byte_budget,
            "processed_source_cache_entries": processed.entries,
            "reader_refresh_scene": reader_refresh_scene_name(self.platform.reader_refresh_scene())
        });
        snapshot["prepared_frame_state"] = serde_json::json!(self.reading.as_ref()
            .map_or("empty", |state| state.next_frame.label()));
        snapshot["prepared_frame_bytes"] = serde_json::json!(self.reading.as_ref()
            .map_or(0, ReadingState::total_prepared_bytes));
        snapshot["prepared_frame_budget"] = serde_json::json!(NEXT_FRAME_BYTES);
        snapshot["reader_checkpoint"] = serde_json::to_value(self.lifecycle.reader_checkpoints.diagnostics())
            .unwrap_or(serde_json::Value::Null);
        if let Some(ui) = self.ui.upgrade() {
            let view = ui.global::<ReaderModel>();
            let (page_w, page_h) = self.reading.as_ref().map_or_else(
                || { let s = view.get_page().size(); (s.width, s.height) },
                ReadingState::page_dimensions,
            );
            let second = view.get_second_page().size();
            let overview = view.get_overview_image().size();
            snapshot["page_size"] = serde_json::json!({ "width": page_w, "height": page_h });
            snapshot["second_page_size"] = serde_json::json!({ "width": second.width, "height": second.height });
            snapshot["overview_image_size"] = serde_json::json!({ "width": overview.width, "height": overview.height });
            snapshot["thumbnails_count"] = serde_json::json!(view.get_thumbnails().row_count());
            snapshot["chapters_count"] = serde_json::json!(view.get_chapters().row_count());
        }
        snapshot
    }

    /// A credential-free proof of the retained source position and reader identity.
    pub fn reader_lifecycle_snapshot(&self) -> Option<serde_json::Value> {
        let state = self.reading.as_ref()?;
        let core = state.visible_core()?;
        let anchor = core.anchor(0);
        let (frame_w, frame_h) = state.page_dimensions();
        let frame = slint::PhysicalSize::new(frame_w, frame_h);
        let second = state.second_page.size();
        let viewport = state.presented_viewport.unwrap_or_else(|| self.reader_render_viewport(core.settings()));
        let mut snapshot = serde_json::json!({
            "comic_id": state.comic_id, "episode_id": state.episode_id,
            "reader_generation": state.generation, "route": self.route,
            "launch_preference": self.preferences.launch,
            "revision": anchor.revision, "page_id": anchor.page_id,
            "page_index": anchor.page_index, "page_number": anchor.page_index + 1,
            "crop_index": core.crop_index(), "crop_count": core.crop_count(),
            "source_x": anchor.source_x, "source_y": anchor.source_y,
            "zoom_ratio": anchor.zoom_ratio, "rotation": anchor.rotation,
            "mode": state.saved.mode, "core_mode": anchor.mode,
            "fit": state.saved.fit, "presented_fit": core.settings().fit.as_str(),
            "target_fit": state.core.as_ref().map(|core| core.settings().fit.as_str()),
            "direction": state.saved.direction,
            "landscape_layout": state.saved.landscape, "cover_alone": state.saved.cover_alone,
            "dither": state.saved.dither,
            "dither_method": normalized_dither_method(&state.saved.dither_method),
            "refresh_mode": normalized_refresh_mode(&state.saved.refresh_mode),
            "fast_mode": state.displayed_dither_settings().is_some_and(|settings| settings.fast_mode),
            "presented_fast_mode": state.displayed_dither_settings().is_some_and(|settings| settings.fast_mode),
            "target_fast_mode": state.core.as_ref().is_some_and(|core| core.settings().fast_mode),
            "reader_refresh_scene": reader_refresh_scene_name(self.platform.reader_refresh_scene()),
            "hardware_y4_available": self.platform.hardware_y4_available(),
            "hardware_dither": state.presented_core.as_ref().is_some_and(|core| core.settings().uses_hardware_dither()),
            "target_hardware_dither": state.core.as_ref().is_some_and(|core| core.settings().uses_hardware_dither()),
            "hardware_y4_requested": self.platform.reader_hardware_y4_requested(),
            "footer": state.saved.footer
        });
        let processing = serde_json::json!({
            "saved_spatial_dither": selected_spatial_dither(state.saved.dither, &state.saved.dither_method).cache_key(),
            "presented_dither_algorithm": reader_dither_identity(core.settings()),
            "target_dither_algorithm": state.core.as_ref().map(|core| reader_dither_identity(core.settings())),
            "presented_cpu_dither": !core.settings().fast_mode && core.settings().spatial_dither.is_some(),
            "raster_version": READER_RASTER_VERSION,
            "viewport_scale_factor": viewport.scale_factor,
        });
        snapshot.as_object_mut()?.extend(processing.as_object()?.clone());
        let presentation = serde_json::json!({
            "demo_strip": state.demo_strip, "transition": core.is_transition(),
            "menu": state.menu, "sheet": state.sheet,
            "render_version": state.version, "rendering": state.rendering,
            "effective_spread": core.is_spread(),
            "viewport_width": viewport.width, "viewport_height": viewport.height,
            "left_page_number": state.metadata.left_page, "right_page_number": state.metadata.right_page,
            "focus_x": state.metadata.focus_x, "focus_y": state.metadata.focus_y,
            "focus_width": state.metadata.focus_width, "focus_height": state.metadata.focus_height,
            "frame_width": frame.width, "frame_height": frame.height,
            "second_frame_width": second.width, "second_frame_height": second.height,
            "thumbnails_loading": state.thumbnails_pending, "thumbnails_count": state.thumbnails.len(),
            "thumbnails_loaded_count": state.thumbnails.iter().filter(|row| row.cached).count(),
            "thumbnail_version": state.thumbnail_version, "thumbnails_rendering": state.thumbnails_rendering,
            "chapters_count": state.chapter_model.row_count(),
            "chapter_page": state.directory.page, "chapter_pages": state.directory.pages,
            "chapter_filter": state.directory.filter, "chapter_descending": state.directory.descending,
            "chapter_capacity": state.directory.capacity
        });
        snapshot.as_object_mut()?.extend(presentation.as_object()?.clone());
        let usage = crate::reader::ReaderResources::shared().cache_usage();
        let processed = crate::reader::ReaderResources::shared().processed_cache_usage();
        let resources = serde_json::json!({ "source_cache_bytes": usage.retained_bytes,
            "source_cache_budget": usage.byte_budget, "source_cache_entries": usage.entries,
            "processed_source_cache_bytes": processed.retained_bytes,
            "processed_source_cache_budget": processed.byte_budget,
            "processed_source_cache_entries": processed.entries });
        snapshot.as_object_mut()?.extend(resources.as_object()?.clone());
        Some(snapshot)
    }
}

fn same_reader_thumbnail(current: &ReaderThumbnail, next: &ReaderThumbnail) -> bool {
    current.page == next.page && current.label == next.label && current.cached == next.cached
        && current.current == next.current && (current.picture == next.picture || {
            // Slint 1.17.1 considers two empty images unequal; loaded buffers retain identity.
            let current_size = current.picture.size();
            let next_size = next.picture.size();
            current_size.width == 0 && current_size.height == 0
                && next_size.width == 0 && next_size.height == 0
        })
}

fn sync_reader_rows<T: Clone + 'static>(model: &VecModel<T>, rows: &[T], same: impl Fn(&T, &T) -> bool) {
    let previous_count = model.row_count();
    for (row, value) in rows.iter().take(previous_count).enumerate() {
        if model.row_data(row).as_ref().is_none_or(|current| !same(current, value)) {
            model.set_row_data(row, value.clone());
        }
    }
    // Keep existing repeater instances alive while images and labels become ready.
    for row in (rows.len()..previous_count).rev() { model.remove(row); }
    for value in rows.iter().skip(previous_count) { model.push(value.clone()); }
}

fn chapter_capacity(logical: (u32, u32), scribe: bool, selecting: bool) -> usize {
    let (width, height) = logical;
    // Keep the adaptive right-hand column and row geometry in sync with ChapterBook.
    let (edge, gap, cover, header, footer, row) = if scribe {
        (48, 40, 250.min(width * 31 / 100), 32 + 64 + 44 + 56, 72, 68)
    } else if width < 560 {
        (12, 10, 154.min(width * 30 / 100), 28 + 48 + 36 + 44, 56, 62)
    } else {
        (20, 18, 188, 28 + 48 + 36 + 44, 56, 62)
    };
    let actions = if width.saturating_sub(2 * edge + gap + cover) < 365 { 48 } else { 0 };
    let selection_heading = if selecting { if scribe { 20 } else { 32 } } else { 0 };
    (height.saturating_sub(header + selection_heading + footer + actions) / row).clamp(1, 64) as usize
}

fn reader_settings(saved: &SavedReaderPreferences, landscape: bool, logical: (u32, u32)) -> ReaderSettings {
    ReaderSettings {
        mode: match saved.mode.as_str() { "panel" => DisplayMode::Panel, "strip" => DisplayMode::Strip, _ => DisplayMode::Page },
        fit: FitMode::parse(&saved.fit).unwrap_or(FitMode::Page),
        direction: if saved.direction == "rtl" { PageDirection::RightToLeft } else { PageDirection::LeftToRight },
        landscape_spread: landscape && logical.1 >= 1100 && saved.landscape == "spread", cover_alone: saved.cover_alone,
        dither: saved.dither, fast_mode: normalized_refresh_mode(&saved.refresh_mode) == "fast",
        spatial_dither: Some(selected_spatial_dither(saved.dither, &saved.dither_method)),
        footer: saved.footer, ..Default::default()
    }
}

fn normalized_refresh_mode(mode: &str) -> &'static str {
    if mode == "fast" { "fast" } else { "normal" }
}

fn reader_refresh_scene_name(scene: ReaderRefreshScene) -> &'static str {
    match scene {
        ReaderRefreshScene::Normal => "normal",
        ReaderRefreshScene::FastContent => "fast_content",
        ReaderRefreshScene::FastOverlay => "fast_overlay",
    }
}

fn reader_global_overlay_visible(ui_visible: Option<bool>, network_pending: bool, toast_pending: bool) -> bool {
    // Visible gray UI wins over an expired intent timestamp. The toast intent
    // also covers toast_text's same-turn interval before its model is set.
    ui_visible.unwrap_or(network_pending) || toast_pending
}

fn reader_hardware_dither(_saved: &SavedReaderPreferences, _available: bool) -> bool {
    // Product settings select mutually exclusive CPU algorithms. Raw Gray8/Y4
    // remains an explicit low-level research path, never a stored UI choice.
    false
}

fn reader_dither_identity(settings: &ReaderSettings) -> &'static str {
    if settings.fast_mode { "binary_bayer4_v1" }
    else if let Some(method) = settings.spatial_dither {
        if settings.dither { method.cache_key() } else { SpatialDither::Off.cache_key() }
    } else if settings.uses_hardware_dither() { "raw_gray8_y4_v1" }
    else if settings.dither { "legacy_bayer4_v1" } else { "off" }
}

fn reader_settings_for_display(saved: &SavedReaderPreferences, landscape: bool,
    logical: (u32, u32), hardware_y4_available: bool) -> ReaderSettings
{
    let mut settings = reader_settings(saved, landscape, logical);
    settings.spatial_dither = Some(selected_spatial_dither(saved.dither, &saved.dither_method));
    settings.hardware_dither = reader_hardware_dither(saved, hardware_y4_available);
    settings
}

fn reader_dither_note(saved: &SavedReaderPreferences, displayed: Option<&ReaderSettings>,
    _hardware_y4_available: bool) -> String
{
    let expected = selected_spatial_dither(saved.dither, &saved.dither_method);
    let actual = displayed.and_then(|settings| settings.spatial_dither.map(|method|
        if settings.dither { method } else { SpatialDither::Off })).unwrap_or(expected);
    let expected_fast = normalized_refresh_mode(&saved.refresh_mode) == "fast";
    let actual_fast = displayed.map_or(expected_fast, |settings| settings.fast_mode);
    let mut note = if actual_fast { i18n::text("spatial_dither_fast_saved_note") }
        else { spatial_dither_note(actual) };
    if actual != expected || actual_fast != expected_fast {
        note.push_str(&i18n::text("spatial_dither_pending_note"));
    }
    note
}

fn reader_visible_pages(core: &ReaderCore) -> Vec<usize> {
    let mut visible = core.spread_indices().into_iter().flatten().collect::<Vec<_>>();
    visible.sort_unstable();
    visible.dedup();
    visible
}

fn reader_source_message(kind: ErrorKind) -> &'static str {
    match kind { ErrorKind::Authentication | ErrorKind::AccountMismatch => "common_session_expired", ErrorKind::Locked => "common_locked",
        ErrorKind::Network | ErrorKind::Http => "common_network_error", ErrorKind::Storage => "common_storage_error", _ => "common_source_error" }
}

fn reader_blocked_message(episode: &Episode, timestamp: i64) -> &'static str {
    if episode.access == EpisodeAccess::Unknown { "common_unknown" }
    else if episode.access == EpisodeAccess::Locked { "common_locked" }
    else if episode.expires_at.is_some_and(|expiry| expiry > 0 && expiry <= timestamp) { "read_access_expired" }
    else { "common_unavailable" }
}

fn reader_next_note(episode: &Episode, timestamp: i64, demo: bool) -> String {
    if !episode.readable_at(timestamp) {
        return i18n::text(if episode.access == EpisodeAccess::Locked { "read_next_locked_note" } else { reader_blocked_message(episode, timestamp) });
    }
    match episode.access {
        EpisodeAccess::Owned => i18n::text("read_next_ready_note"),
        EpisodeAccess::Free => i18n::text("read_next_free_note"),
        EpisodeAccess::Temporary => {
            let access = if demo { episode.extra["access_label"].as_str().map(str::to_owned) } else { None }
                .or_else(|| episode.expires_at.filter(|expiry| *expiry > 0 && *expiry > timestamp).and_then(|expiry| chrono::DateTime::from_timestamp(expiry, 0))
                    .map(|expiry| i18n::format("read_temporary_until", &[("time", (expiry + chrono::Duration::hours(8)).format("%Y-%m-%d %H:%M").to_string())])));
            access.map(|access| i18n::format("read_next_access_note", &[("access", access)]))
                .unwrap_or_else(|| i18n::text("read_next_temporary_note"))
        }
        _ => i18n::text("common_unknown"),
    }
}

fn reader_episode_title(episode: &Episode) -> String {
    i18n::format("read_episode_title", &[("order", display_order(episode.order)), ("title", episode.title.clone())])
}

fn reader_episode_summary(episode: &Episode) -> String {
    i18n::format("read_episode_summary", &[("order", display_order(episode.order)), ("title", episode.title.clone())])
}

fn attach_demo_panels(core: &mut ReaderCore, demo: Option<&DemoData>) -> Result<()> {
    let Some(demo) = demo else { return Ok(()); };
    for page in core.index().images.clone() {
        if let Some(panels) = demo.panels.get(&page.id) {
            core.set_panel_map(&page.id, panels.iter().map(|panel| NormalizedRect { x: panel.x, y: panel.y, width: panel.width, height: panel.height }).collect())?;
        }
    }
    Ok(())
}

fn reader_viewport(mut logical: (u32, u32), landscape: bool, settings: &ReaderSettings, scale: f32) -> Viewport {
    if landscape { logical = (logical.1, logical.0); }
    let columns = if landscape && settings.landscape_spread && settings.mode == DisplayMode::Page && settings.fit == FitMode::Page { 2.0 } else { 1.0 };
    Viewport { width: (logical.0.max(1) as f32 * scale / columns).round() as u32,
        height: (logical.1.max(1) as f32 * scale).round() as u32, scale_factor: scale }
}

#[cfg(test)]
fn prepare_reader_frame(core: &mut ReaderCore, files: &ReaderFiles, viewport: Viewport, overview_size: (u32, u32), cancelled: &AtomicBool) -> Result<PreparedOutcome> {
    prepare_reader_frame_profiled_mode(core, files, viewport, overview_size, cancelled, None, false)
}

#[cfg(test)]
fn prepare_reader_frame_profiled(core: &mut ReaderCore, files: &ReaderFiles, viewport: Viewport,
    overview_size: (u32, u32), cancelled: &AtomicBool,
    profile: Option<&mut crate::reader::ReaderPreparationProfile>,
) -> Result<PreparedOutcome> {
    prepare_reader_frame_profiled_mode(core, files, viewport, overview_size, cancelled, profile, false)
}

#[cfg(test)]
fn prepare_reader_frame_profiled_mode(core: &mut ReaderCore, files: &ReaderFiles, viewport: Viewport,
    overview_size: (u32, u32), cancelled: &AtomicBool,
    profile: Option<&mut crate::reader::ReaderPreparationProfile>, defer_rgb: bool,
) -> Result<PreparedOutcome> {
    prepare_reader_frame_profiled_mode_with_proof(core, files, viewport, overview_size, cancelled, profile, defer_rgb).0
}

fn prepare_reader_frame_profiled_mode_with_proof(core: &mut ReaderCore, files: &ReaderFiles, viewport: Viewport,
    overview_size: (u32, u32), cancelled: &AtomicBool,
    mut profile: Option<&mut crate::reader::ReaderPreparationProfile>, defer_rgb: bool,
) -> (Result<PreparedOutcome>, Option<(crate::image_integrity::ValidatedImage, crate::reader::SourcePreparation, Option<SourceStamp>)>) {
    let (raw, proof) = match prepare_reader_raw_frame_with_proof(core, files, viewport, overview_size, cancelled, profile.as_deref_mut()) {
        Ok(value) => value,
        Err(error) => return (Err(error), None),
    };
    (prepare_raw_outcome_mode(raw, cancelled, profile, defer_rgb), proof)
}

fn prepare_reader_raw_frame_with_proof(core: &mut ReaderCore, files: &ReaderFiles, viewport: Viewport,
    overview_size: (u32, u32), cancelled: &AtomicBool,
    mut profile: Option<&mut crate::reader::ReaderPreparationProfile>,
) -> Result<(RawOutcome, Option<(crate::image_integrity::ValidatedImage, crate::reader::SourcePreparation, Option<SourceStamp>)>)> {
    let index = core.index();
    let primary_index = core.page_index();
    let spread = core.is_spread();
    let pair = if spread { core.spread_indices() } else { [Some(primary_index), None] };
    let preparation = core.source_preparation(viewport);
    let receipt_gen_before = crate::store::page_receipt_generation();
    let mut sources = Vec::new();
    let mut missing = Vec::new();
    for position in pair.into_iter().flatten() {
        if cancelled.load(Ordering::Acquire) { return Ok((RawOutcome::Cancelled, None)); }
        let source = files.prepared_source_profiled(&index, position, None, preparation, cancelled, profile.as_deref_mut());
        if cancelled.load(Ordering::Acquire) { return Ok((RawOutcome::Cancelled, None)); }
        if let Some(Some(source)) = source? { sources.push((position, source)); }
        else { missing.push(position); }
    }
    if cancelled.load(Ordering::Acquire) { return Ok((RawOutcome::Cancelled, None)); }
    if !missing.is_empty() { return Ok((RawOutcome::Missing(missing), None)); }
    let single_proof = (!spread && core.settings().mode == DisplayMode::Page && sources.len() == 1)
        .then(|| {
            let stamp = capture_source_stamp(files, index, primary_index, receipt_gen_before);
            (sources[0].1.proof().clone(), preparation, stamp)
        });
    let raw = render_reader_sources(core, sources, viewport, overview_size, cancelled, profile)?;
    Ok((raw, single_proof))
}

fn render_reader_sources(core: &mut ReaderCore,
    sources: Vec<(usize, crate::reader::PreparedGraySource)>, viewport: Viewport,
    overview_size: (u32, u32), cancelled: &AtomicBool,
    mut profile: Option<&mut crate::reader::ReaderPreparationProfile>,
) -> Result<RawOutcome> {
    let index = core.index().clone();
    let primary_index = core.page_index();
    let spread = core.is_spread();
    let pair = if spread { core.spread_indices() } else { [Some(primary_index), None] };
    let source = &sources.iter().find(|(position, _)| *position == primary_index).or_else(|| sources.first())
        .context("The visible page has no verified source")?.1;
    if cancelled.load(Ordering::Acquire) { return Ok(RawOutcome::Cancelled); }
    let Some(rendered) = core.render_prepared_source_luma_cancellable(&source, viewport, cancelled,
        profile.as_deref_mut())? else { return Ok(RawOutcome::Cancelled); };
    if cancelled.load(Ordering::Acquire) { return Ok(RawOutcome::Cancelled); }
    let mut metadata = FrameMetadata { overlap: rendered.overlap_from_previous, ratio: rendered.crop.width as f32 / rendered.crop.height.max(1) as f32,
        focus_x: rendered.crop.x as f32 / rendered.source_width.max(1) as f32,
        focus_y: rendered.crop.y as f32 / rendered.source_height.max(1) as f32,
        focus_width: rendered.crop.width as f32 / rendered.source_width.max(1) as f32,
        focus_height: rendered.crop.height as f32 / rendered.source_height.max(1) as f32, ..Default::default() };
    let dark_fraction = rendered.dark_fraction;
    let mut primary = Some(raw_raster(rendered));
    let mut second = None;
    let mut page = None;
    if spread {
        for (slot, position) in pair.into_iter().enumerate() {
            let raster = if let Some(position) = position {
                if position == primary_index { primary.take() }
                else {
                    if cancelled.load(Ordering::Acquire) { return Ok(RawOutcome::Cancelled); }
                    let leaf_source = &sources.iter().find(|(index, _)| *index == position)
                        .context("A spread leaf is unavailable")?.1;
                    let mut leaf = ReaderCore::new(index.clone(), core.settings().clone())?;
                    leaf.set_landscape(false);
                    leaf.set_page(position)?;
                    if cancelled.load(Ordering::Acquire) { return Ok(RawOutcome::Cancelled); }
                    let Some(rendered) = leaf.render_prepared_source_luma_cancellable(leaf_source, viewport, cancelled,
                        profile.as_deref_mut())? else { return Ok(RawOutcome::Cancelled); };
                    Some(raw_raster(rendered))
                }
            } else { None };
            let number = position.map_or_else(|| if primary_index == 0 { 0 } else { index.images.len() as i32 + 1 }, |position| position as i32 + 1);
            if slot == 0 { page = raster; metadata.left_page = number; }
            else { second = raster; metadata.right_page = number; }
        }
    } else { page = primary.take(); metadata.left_page = primary_index as i32 + 1; }
    let overview = if core.settings().mode == DisplayMode::Panel {
        if cancelled.load(Ordering::Acquire) { return Ok(RawOutcome::Cancelled); }
        let mut overview = ReaderCore::new(index, ReaderSettings { dither: core.settings().dither,
            hardware_dither: core.settings().hardware_dither, ..Default::default() })?;
        overview.set_page(primary_index)?;
        let size = Viewport::new(overview_size.0, overview_size.1);
        let Some(rendered) = overview.render_prepared_source_luma_cancellable(&source, size, cancelled,
            profile.as_deref_mut())? else { return Ok(RawOutcome::Cancelled); };
        Some(raw_raster(rendered))
    } else { None };
    if cancelled.load(Ordering::Acquire) { return Ok(RawOutcome::Cancelled); }
    // An empty physical spread leaf still occupies its own source-independent slot.
    let page = page.unwrap_or_else(|| RawRaster { luma: vec![255], width: 1, height: 1 });
    Ok(RawOutcome::Ready(RawFrame { page, second, overview, metadata, dark_fraction }))
}

#[cfg(test)]
fn prepare_next_frame(core: ReaderCore, key: NextFrameKey, files: &ReaderFiles,
    cancelled: &AtomicBool, profile: Option<&mut crate::reader::ReaderPreparationProfile>,
) -> Result<Option<NextFrame>> {
    prepare_next_frame_mode(core, key, files, cancelled, profile, false)
}

fn prepare_next_frame_mode(mut core: ReaderCore, key: NextFrameKey, files: &ReaderFiles,
    cancelled: &AtomicBool, mut profile: Option<&mut crate::reader::ReaderPreparationProfile>,
    defer_rgb: bool,
) -> Result<Option<NextFrame>> {
    if cancelled.load(Ordering::Acquire) { return Ok(None); }
    let position = core.page_index();
    let preparation = core.source_preparation(key.viewport);
    let receipt_gen_before = crate::store::page_receipt_generation();
    // This local-only lookup is also the existence check. A receipt lookup can
    // perform integrity work and therefore never belongs on the UI thread.
    let source = files.prepared_source_profiled(core.index(), position, None, preparation, cancelled, profile.as_deref_mut())?;
    if cancelled.load(Ordering::Acquire) { return Ok(None); }
    let Some(Some(source)) = source else { return Ok(None); };
    let proof = source.proof().clone();
    let source_stamp = capture_source_stamp(files, core.index(), position, receipt_gen_before);
    let outcome = render_reader_sources(&mut core, vec![(position, source)], key.viewport,
        (1, 1), cancelled, profile.as_deref_mut())?;
    if cancelled.load(Ordering::Acquire) { return Ok(None); }
    if let RawOutcome::Ready(frame) = &outcome {
        // Check the previous Vec-capacity bound before allocating shared pixels.
        // At conversion only one raster has both its old and new storage alive.
        let raw_extra = std::mem::size_of::<RawFrame>().saturating_sub(std::mem::size_of::<PreparedFrame>()) as u64;
        let payload_bytes = if defer_rgb && frame.second.is_none() && frame.overview.is_none() {
            frame.page.luma.len() as u64
        } else {
            frame.pixel_capacity()
        };
        let retained = next_frame_metadata_bytes(&key, &core, &proof)
            .saturating_add(raw_extra).saturating_add(payload_bytes);
        if retained > NEXT_FRAME_BYTES { return Ok(None); }
    }
    let outcome = prepare_raw_outcome_mode(outcome, cancelled, profile, defer_rgb)?;
    let PreparedOutcome::Ready(frame) = outcome else { return Ok(None); };
    let candidate = NextFrame { key, core, frame, proof, preparation, source_stamp };
    if candidate.retained_bytes() > NEXT_FRAME_BYTES { return Ok(None); }
    Ok(Some(candidate))
}

#[cfg(test)]
fn reuse_next_frame(core: &mut ReaderCore, next: NextFrame, files: &ReaderFiles,
    viewport: Viewport, overview_size: (u32, u32), cancelled: &AtomicBool,
    profile: Option<&mut crate::reader::ReaderPreparationProfile>, trace: Option<Operation>,
) -> Result<PreparedOutcome> {
    reuse_next_frame_mode_with_proof(core, next, files, viewport, overview_size, cancelled, profile, trace, false).0
}

fn reuse_next_frame_mode_with_proof(core: &mut ReaderCore, next: NextFrame, files: &ReaderFiles,
    viewport: Viewport, overview_size: (u32, u32), cancelled: &AtomicBool,
    mut profile: Option<&mut crate::reader::ReaderPreparationProfile>, trace: Option<Operation>,
    defer_rgb: bool,
) -> (Result<PreparedOutcome>, Option<(crate::image_integrity::ValidatedImage, crate::reader::SourcePreparation, Option<SourceStamp>)>) {
    if cancelled.load(Ordering::Acquire) { return (Ok(PreparedOutcome::Cancelled), None); }
    let preparation = core.source_preparation(viewport);
    let receipt_gen_before = crate::store::page_receipt_generation();
    let same_preparation = next.preparation == preparation
        && next.key.target.matches(core);
    let previous = same_preparation.then_some(&next.proof);
    let source = match files.prepared_source_profiled(core.index(), core.page_index(), previous,
        preparation, cancelled, profile.as_deref_mut()) {
        Ok(source) => source,
        Err(error) => return (Err(error), None),
    };
    if cancelled.load(Ordering::Acquire) { return (Ok(PreparedOutcome::Cancelled), None); }
    match source {
        Some(None) => {
            // Only a fresh read/hash and the resolver's current receipt/object
            // checks can authorize using the previously rendered pixels.
            if let Some(trace) = trace { trace.mark("prepared_frame_hit"); }
            let stamp = capture_source_stamp(files, core.index(), core.page_index(), receipt_gen_before);
            *core = next.core;
            (Ok(PreparedOutcome::Ready(next.frame)), Some((next.proof, next.preparation, stamp)))
        }
        Some(Some(source)) => {
            if let Some(trace) = trace { trace.mark("prepared_frame_source_changed"); }
            // Drop old pixels before the fallback allocates a replacement.
            drop(next);
            let proof = source.proof().clone();
            let position = core.page_index();
            let stamp = capture_source_stamp(files, core.index(), position, receipt_gen_before);
            let raw = match render_reader_sources(core, vec![(position, source)], viewport,
                overview_size, cancelled, profile.as_deref_mut()) {
                Ok(raw) => raw,
                Err(error) => return (Err(error), None),
            };
            (prepare_raw_outcome_mode(raw, cancelled, profile, defer_rgb), Some((proof, preparation, stamp)))
        }
        None => {
            if let Some(trace) = trace { trace.mark("prepared_frame_source_missing"); }
            (Ok(PreparedOutcome::Missing(vec![core.page_index()])), None)
        }
    }
}

fn raw_raster(rendered: RenderedLumaPage) -> RawRaster {
    RawRaster { luma: rendered.luma, width: rendered.width, height: rendered.height }
}

fn prepare_raster(raw: RawRaster, cancelled: &AtomicBool) -> Result<Option<Raster>> {
    let Some(pixels) = PreparedPixels::from_luma_owned(raw.luma, raw.width, raw.height,
        || cancelled.load(Ordering::Acquire))? else { return Ok(None); };
    Ok(Some(Raster { width: pixels.width(), height: pixels.height(), pixels }))
}

fn prepare_raster_deferred(raw: RawRaster, cancelled: &AtomicBool) -> Result<Option<Raster>> {
    let Some(pixels) = PreparedPixels::from_luma_deferred(raw.luma, raw.width, raw.height,
        || cancelled.load(Ordering::Acquire))? else { return Ok(None); };
    Ok(Some(Raster { width: pixels.width(), height: pixels.height(), pixels }))
}

fn prepare_raw_frame_mode(raw: RawFrame, cancelled: &AtomicBool, defer_rgb: bool) -> Result<Option<PreparedFrame>> {
    let RawFrame { page, second, overview, metadata, dark_fraction } = raw;
    let defer_primary = defer_rgb && second.is_none() && overview.is_none();
    let Some(page) = (if defer_primary {
        prepare_raster_deferred(page, cancelled)?
    } else {
        prepare_raster(page, cancelled)?
    }) else { return Ok(None); };
    let second = match second {
        Some(raw) => Some(prepare_raster(raw, cancelled)?.ok_or_else(|| anyhow::anyhow!("cancelled"))?),
        None => None,
    };
    let overview = match overview {
        Some(raw) => Some(prepare_raster(raw, cancelled)?.ok_or_else(|| anyhow::anyhow!("cancelled"))?),
        None => None,
    };
    if cancelled.load(Ordering::Acquire) { return Ok(None); }
    Ok(Some(PreparedFrame { page, second, overview, metadata, dark_fraction }))
}

fn prepare_raw_outcome_mode(raw: RawOutcome, cancelled: &AtomicBool,
    mut profile: Option<&mut crate::reader::ReaderPreparationProfile>, defer_rgb: bool) -> Result<PreparedOutcome>
{
    let frame = match raw {
        RawOutcome::Ready(frame) => frame,
        RawOutcome::Missing(pages) => return Ok(PreparedOutcome::Missing(pages)),
        RawOutcome::Cancelled => return Ok(PreparedOutcome::Cancelled),
    };
    let started = profile.as_ref().map(|_| Span::start());
    let result = match prepare_raw_frame_mode(frame, cancelled, defer_rgb) {
        Ok(Some(frame)) => Ok(Some(frame)),
        Ok(None) => Ok(None),
        Err(_) if cancelled.load(Ordering::Acquire) => Ok(None),
        Err(error) => Err(error),
    };
    if let (Some(profile), Some(started)) = (profile.as_deref_mut(), started) {
        profile.stages.entry("worker_pixel_prepare").or_default()
            .record(started.finish(), matches!(&result, Ok(Some(_))));
    }
    Ok(match result? { Some(frame) => PreparedOutcome::Ready(frame), None => PreparedOutcome::Cancelled })
}

fn record_pixel_prepare(trace: Operation, profile: Option<&crate::reader::ReaderPreparationProfile>, frame: Option<&PreparedFrame>) {
    let stage = profile.and_then(|profile| profile.stages.get("worker_pixel_prepare"));
    let pixel_bytes = frame.map_or(0, PreparedFrame::pixel_bytes);
    let format = if frame.is_some_and(|frame| frame.page.pixels.is_deferred_luma()) {
        "direct_gray8"
    } else {
        "shared_rgb8"
    };
    trace.record("worker_pixel_prepare", &serde_json::json!({
        "attempted": stage.is_some(), "stage": stage,
        "completed_copy_bytes": if stage.is_some_and(|stage| stage.completed > 0) { pixel_bytes } else { 0 },
        "retained_pixel_bytes": pixel_bytes, "format": format,
        "ready_frame_reused": frame.is_some() && stage.is_none(),
    }));
}

#[cfg(test)]
fn rendered_raster(rendered: crate::reader::RenderedPage) -> Raster {
    let luma = rendered.rgba.chunks_exact(4).map(|px| px[0]).collect();
    prepare_raster(RawRaster { luma, width: rendered.width, height: rendered.height },
        &AtomicBool::new(false)).unwrap().unwrap()
}

#[cfg(test)]
fn rgba_raster(rgba: Vec<u8>, width: u32, height: u32) -> Raster {
    let luma = rgba.chunks_exact(4).map(|px| px[0]).collect();
    prepare_raster(RawRaster { luma, width, height }, &AtomicBool::new(false)).unwrap().unwrap()
}

fn raster_image(raster: Raster) -> slint::Image {
    raster.pixels.into_image()
}

fn raster_image_ref(raster: &Raster) -> slint::Image {
    raster.pixels.image()
}

#[cfg(test)]
#[path = "immersive_reader_tests.rs"]
mod immersive_reader_tests;

#[cfg(test)]
#[path = "reader_performance_tests.rs"]
mod reader_performance_tests;

#[cfg(test)]
#[path = "prepared_reader_tests.rs"]
mod prepared_reader_tests;

#[cfg(test)]
#[path = "prepared_reader_source_tests.rs"]
mod prepared_reader_source_tests;

#[cfg(test)]
#[path = "hardware_dither_tests.rs"]
mod hardware_dither_tests;

#[cfg(test)]
#[path = "fast_reader_tests.rs"]
mod fast_reader_tests;

#[cfg(test)]
#[path = "spatial_dither_tests.rs"]
mod spatial_dither_tests;

#[cfg(test)]
#[path = "reader_directory_tests.rs"]
mod reader_directory_tests;

#[cfg(test)]
#[path = "discrete_fit_tests.rs"]
mod discrete_fit_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn acquisition() -> ReaderAcquisition {
        ReaderAcquisition { task_id: "reader-task".into(), task_generation: 7, reader_generation: 41,
            revision: "current-revision".into(), visible: vec![17, 18], requested: vec![18, 19, 20] }
    }

    fn failed_record() -> DownloadRecord {
        DownloadRecord { id: "reader-task".into(), generation: 7, episode_id: "episode-12".into(),
            revision: "current-revision".into(), status: DownloadStatus::Failed, ..Default::default() }
    }

    #[test]
    fn current_missing_leaf_uses_only_its_owned_acquisition_failure() {
        let request = acquisition();
        let record = failed_record();
        assert!(request.failed_for(&record, 41, "episode-12", "current-revision", &[17, 18], &[18], false));
        // A ready visible page wins even when an adjacent prefetch failed.
        assert!(!request.failed_for(&record, 41, "episode-12", "current-revision", &[17, 18], &[], false));
        // This visible page was not part of the failed acquisition.
        assert!(!request.failed_for(&record, 41, "episode-12", "current-revision", &[17, 18], &[17], false));
    }

    #[test]
    fn historical_retained_reader_revision_and_task_generations_cannot_mask_new_pages() {
        let request = acquisition();
        let original = failed_record();
        let mut history = original.clone();
        history.retained = true;
        assert!(!request.failed_for(&history, 41, "episode-12", "current-revision", &[17, 18], &[18], false));
        history = original.clone(); history.generation = 6;
        assert!(!request.failed_for(&history, 41, "episode-12", "current-revision", &[17, 18], &[18], false));
        history = original.clone(); history.revision = "old-revision".into();
        assert!(!request.failed_for(&history, 41, "episode-12", "current-revision", &[17, 18], &[18], false));
        assert!(!request.failed_for(&original, 42, "episode-12", "current-revision", &[17, 18], &[18], false));
        assert!(!request.failed_for(&original, 41, "episode-12", "current-revision", &[19, 20], &[19], false));
    }

    #[test]
    fn newly_missing_pages_can_start_a_new_window_without_blindly_replaying_old_failure() {
        let request = acquisition();
        let record = failed_record();
        assert!(request.failed_for(&record, 41, "episode-12", "current-revision", &[17, 18], &[18, 19], true));
        // A newly invalidated current page was not in the old failed request.
        assert!(!request.failed_for(&record, 41, "episode-12", "current-revision", &[17, 18], &[17, 18], true));
    }

    #[test]
    fn spread_requires_an_eligible_large_landscape_canvas() {
        let saved = SavedReaderPreferences::default();
        assert!(!reader_settings(&saved, true, (618, 824)).landscape_spread);
        assert!(!reader_settings(&saved, true, (632, 840)).landscape_spread);
        assert!(!reader_settings(&saved, false, (930, 1240)).landscape_spread);
        assert!(reader_settings(&saved, true, (930, 1240)).landscape_spread);
        let mut single = saved;
        single.landscape = "single".into();
        let settings = reader_settings(&single, true, (930, 1240));
        assert!(!settings.landscape_spread);
        assert_eq!(settings.fit, FitMode::Page);
        single.fit = "width".into();
        assert_eq!(reader_settings(&single, true, (930, 1240)).fit, FitMode::Width);
    }

    #[test]
    fn readable_access_and_unknown_prices_do_not_fabricate_ownership() {
        let free = Episode { access: EpisodeAccess::Free, pay_gold: Some(32.0), ..Default::default() };
        assert_eq!(reader_next_note(&free, 100, false), i18n::text("read_next_free_note"));
        let temporary = Episode { access: EpisodeAccess::Temporary, expires_at: Some(200), ..Default::default() };
        let note = reader_next_note(&temporary, 100, false);
        assert!(!note.contains(&i18n::text("common_owned")));
        assert_eq!(reader_blocked_message(&temporary, 201), "read_access_expired");
        let no_expiry = Episode { access: EpisodeAccess::Temporary, expires_at: Some(0), ..Default::default() };
        assert_eq!(reader_next_note(&no_expiry, 100, false), i18n::text("read_next_temporary_note"));
        let unknown = Episode { access: EpisodeAccess::Unknown, pay_gold: Some(32.0), ..Default::default() };
        assert_eq!(reader_blocked_message(&unknown, 100), "common_unknown");
        assert_eq!(reader_next_note(&unknown, 100, false), i18n::text("common_unknown"));
    }
}
