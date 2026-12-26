//! Persistent application state and domain/store/demo/online bindings for the
//! zero-Slint native E-ink manga client (`bilicomics`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kindle_app_shell::ShelfSort;
use kindle_comic_kit::ReadingMode as ComicReadingMode;
use kindle_eink_ui::app_runner::resolve_frontlight_capabilities;
use kindle_eink_ui::{FrontlightControl, SurfaceGeometry};
use kindle_hw::gestures::TapZonePreset;
use kindle_hw::profile::DeviceProfile as HwProfile;
use kindle_hw::refresh_policy::{RefreshPolicyConfig, RefreshPreset};
use serde::{Deserialize, Serialize};

use crate::demo;
use crate::domain::{Comic, ComicDetail, Episode, EpisodeAccess, ReadingAnchor, ReadingMode};
use crate::i18n;
use crate::platform::DeviceProfile;
use crate::reader::{FitMode, PageDirection, SpatialDither};
use crate::store::{DownloadRecord, DownloadStatus, Store};

pub const ACCOUNT_DEMO: &str = "demo";
pub const ACCOUNT_LOCAL: &str = "local";

/// Launch configuration for [`crate::eink_ui::BiliEinkApp`].
#[derive(Clone, Debug)]
pub struct AppConfig {
    pub data_dir: PathBuf,
    pub device: DeviceProfile,
    pub demo: bool,
    pub offline: bool,
    pub initial_screen: Screen,
}

impl AppConfig {
    pub fn hw_profile(&self) -> HwProfile {
        self.device.to_hw()
    }
}

/// Top-level application screens.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Screen {
    #[default]
    Shelf,
    Explore,
    Rank,
    Search,
    Detail,
    Reader,
    Downloads,
    QrLogin,
    Settings,
    Sleep,
}

impl Screen {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "shelf" | "bookshelf" => Some(Self::Shelf),
            "explore" | "recommend" | "discover" => Some(Self::Explore),
            "rank" | "ranking" => Some(Self::Rank),
            "search" => Some(Self::Search),
            "detail" | "comic" => Some(Self::Detail),
            "reader" | "read" => Some(Self::Reader),
            "downloads" | "download" | "queue" => Some(Self::Downloads),
            "login" | "qr" | "qrlogin" | "auth" => Some(Self::QrLogin),
            "account" | "settings" => Some(Self::Settings),
            "sleep" => Some(Self::Sleep),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shelf => "shelf",
            Self::Explore => "explore",
            Self::Rank => "rank",
            Self::Search => "search",
            Self::Detail => "detail",
            Self::Reader => "reader",
            Self::Downloads => "downloads",
            Self::QrLogin => "login",
            Self::Settings => "settings",
            Self::Sleep => "sleep",
        }
    }
}

/// Shelf filter tab selections.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ShelfFilter {
    #[default]
    All,
    Reading,
    Downloaded,
    Favorites,
}

/// Detail episode filter selections.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DetailFilter {
    #[default]
    All,
    Unread,
    Cached,
    Bookmarks,
}

/// Explore tab selections (categories & rankings).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ExploreTab {
    #[default]
    All,
    Hot,
    Completed,
    New,
}

/// Pending episode unlock quote fetched from `payments.rs::purchase_info`.
#[derive(Clone, Debug, PartialEq)]
pub struct UnlockQuoteState {
    pub comic_id: String,
    pub episode_id: String,
    pub pay_gold: Option<f64>,
    pub wallet_summary: Option<String>,
}

/// Active overlay sub-panel inside the Manga Reader.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReaderOverlay {
    #[default]
    None,
    Episodes,
    Settings,
    Frontlight,
    RefreshPolicy,
}

/// Active reading session state backed by `domain::ComicDetail` and `ReadingAnchor`.
#[derive(Clone, Debug)]
pub struct ReaderSession {
    pub comic_id: String,
    pub comic_title: String,
    pub episode_id: String,
    pub episode_title: String,
    pub episode_index: usize,
    pub page_index: usize,
    pub total_pages: usize,
    pub page_paths: Vec<Option<PathBuf>>,
    /// Per-page native `(width, height)` dimensions from `ImageIndex` or local
    /// image headers; `(0, 0)` marks unknown dimensions that fall back to canvas size.
    pub page_dims: Vec<(u32, u32)>,
}

impl ReaderSession {
    /// Resolve per-page `(width, height)` metadata for spread planning,
    /// falling back to `fallback` only for pages whose dimensions are `0`/unknown.
    pub fn resolved_page_dims(&self, fallback: (u32, u32)) -> Vec<(u32, u32)> {
        let fb = (fallback.0.max(1), fallback.1.max(1));
        (0..self.total_pages)
            .map(|idx| {
                self.page_dims
                    .get(idx)
                    .copied()
                    .filter(|&(w, h)| w > 0 && h > 0)
                    .unwrap_or(fb)
            })
            .collect()
    }
}

/// Persistent preferences stored in SQLite `preferences` table.
#[derive(Clone, Debug)]
pub struct EinkPreferences {
    pub reading_mode: ComicReadingMode,
    pub direction: PageDirection,
    pub fit: FitMode,
    pub dither: SpatialDither,
    pub smart_crop: bool,
    pub split_wide: bool,
    pub contrast: i32,
    pub gamma: f32,
    pub sharpen: f32,
    pub refresh_preset: RefreshPreset,
    pub full_refresh_every: u32,
    pub nav_full_refresh: bool,
    pub portrait_rotated_180: bool,
    pub dark_mode: bool,
    pub sleep_cover_enabled: bool,
    pub keep_awake: bool,
    pub tap_cover_open_reader: bool,
    pub tap_zone_preset: TapZonePreset,
    pub shelf_show_progress: bool,
    pub shelf_show_badge: bool,
    pub brightness: u8,
    pub warmth: u8,
}

impl Default for EinkPreferences {
    fn default() -> Self {
        Self {
            reading_mode: ComicReadingMode::RightToLeft,
            direction: PageDirection::RightToLeft,
            fit: FitMode::Page,
            dither: SpatialDither::Bayer8,
            smart_crop: false,
            split_wide: false,
            contrast: 0,
            gamma: 1.0,
            sharpen: 0.0,
            refresh_preset: RefreshPreset::Fast,
            full_refresh_every: 6,
            nav_full_refresh: false,
            portrait_rotated_180: false,
            dark_mode: false,
            sleep_cover_enabled: true,
            keep_awake: false,
            tap_cover_open_reader: false,
            tap_zone_preset: TapZonePreset::StandardThreeZone,
            shelf_show_progress: true,
            shelf_show_badge: true,
            brightness: 12,
            warmth: 8,
        }
    }
}

impl EinkPreferences {
    pub fn to_refresh_policy(&self) -> RefreshPolicyConfig {
        RefreshPolicyConfig {
            preset: self.refresh_preset,
            reader_full_every: self.full_refresh_every,
            ..RefreshPolicyConfig::default()
        }
    }
}

/// Core data container holding SQLite store, catalog, local/online asset paths,
/// downloads, preferences, and frontlight controller.
pub struct CoreState {
    pub config: AppConfig,
    pub account_id: String,
    pub account_name: String,
    pub signed_in: bool,
    pub store: Option<Store>,
    pub comics: Vec<Comic>,
    pub online_explore: Vec<Comic>,
    pub online_explore_by_tab: BTreeMap<ExploreTab, Vec<Comic>>,
    pub online_search: Option<(String, Vec<Comic>)>,
    pub wallet_summary: Option<String>,
    pub pending_unlock_quote: Option<UnlockQuoteState>,
    pub details: BTreeMap<String, ComicDetail>,
    pub cover_paths: BTreeMap<String, PathBuf>,
    pub episode_pages: BTreeMap<String, Vec<PathBuf>>,
    pub downloads: Vec<DownloadRecord>,
    pub prefs: EinkPreferences,
    pub frontlight: FrontlightControl,
    pub storage_usage_bytes: u64,
    pub qr_payload: String,
    pub qr_key: Option<String>,
    pub qr_status: String,
    pub qr_revision: u64,
    pub surface_geom: SurfaceGeometry,
    pub deferred_loaded: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DemoAssetIndex {
    account_name: String,
    cover_paths: BTreeMap<String, PathBuf>,
    episode_pages: BTreeMap<String, Vec<PathBuf>>,
}

fn load_cached_demo_index(demo_dir: &Path) -> Option<DemoAssetIndex> {
    let raw = fs::read(demo_dir.join("demo-index.json")).ok()?;
    let index: DemoAssetIndex = serde_json::from_slice(&raw).ok()?;
    if index.cover_paths.is_empty() && index.episode_pages.is_empty() {
        return None;
    }
    if let Some(first_cover) = index.cover_paths.values().next()
        && !first_cover.is_file()
    {
        return None;
    }
    if let Some(first_page) = index.episode_pages.values().flatten().next()
        && !first_page.is_file()
    {
        return None;
    }
    Some(index)
}

fn save_cached_demo_index(demo_dir: &Path, index: &DemoAssetIndex) {
    if let Ok(bytes) = serde_json::to_vec(index) {
        let target = demo_dir.join("demo-index.json");
        let tmp = demo_dir.join("demo-index.json.tmp");
        if fs::write(&tmp, bytes).is_ok() {
            let _ = fs::rename(&tmp, &target);
        }
    }
}

impl CoreState {
    pub fn load(config: AppConfig, surface_geom: SurfaceGeometry) -> Self {
        let account_id = if config.demo {
            ACCOUNT_DEMO.to_owned()
        } else {
            ACCOUNT_LOCAL.to_owned()
        };
        let db_path = if config.demo {
            config.data_dir.join("demo").join("state.sqlite3")
        } else {
            config.data_dir.join("state.sqlite3")
        };

        let mut store = Store::open(&db_path).ok();
        let mut comics = Vec::new();
        let mut details = BTreeMap::new();
        let mut cover_paths = BTreeMap::new();
        let mut episode_pages = BTreeMap::new();
        let mut account_name = if config.demo {
            i18n::text("eink_acct_demo_user")
        } else if config.offline {
            i18n::text("eink_acct_offline_user")
        } else {
            i18n::text("eink_acct_guest")
        };

        let defer_non_shelf = config.initial_screen == Screen::Shelf;

        if config.demo {
            let demo_dir = config.data_dir.join("demo");
            let existing_comics = store
                .as_ref()
                .and_then(|st| st.load_comics(&account_id).ok())
                .unwrap_or_default();
            if !existing_comics.is_empty()
                && let Some(cached) = load_cached_demo_index(&demo_dir)
            {
                account_name = cached.account_name;
                comics = existing_comics;
                cover_paths = cached.cover_paths;
                episode_pages = cached.episode_pages;
                if !defer_non_shelf
                    && let Some(st) = store.as_ref()
                {
                    for comic in &comics {
                        if let Ok(Some(detail)) = st.load_detail(&account_id, &comic.id) {
                            details.insert(comic.id.clone(), detail);
                        }
                    }
                }
            } else if let Ok(loaded) = demo::load(&demo_dir) {
                account_name = loaded.account_name;
                comics = loaded.comics;
                for detail in loaded.details {
                    details.insert(detail.comic.id.clone(), detail);
                }
                cover_paths = loaded.covers;
                episode_pages = loaded.pages;
                if let Some(st) = store.as_mut() {
                    let _ = st.save_comics(&account_id, &comics);
                    for detail in details.values() {
                        let _ = st.save_detail(&account_id, detail);
                    }
                    for index in &loaded.indices {
                        let _ = st.save_index(&account_id, index);
                    }
                }
                save_cached_demo_index(
                    &demo_dir,
                    &DemoAssetIndex {
                        account_name: account_name.clone(),
                        cover_paths: cover_paths.clone(),
                        episode_pages: episode_pages.clone(),
                    },
                );
            } else {
                let (fallback_comics, fallback_details) = build_builtin_offline_catalog();
                comics = fallback_comics;
                details = fallback_details;
            }
        } else if let Some(st) = store.as_ref() {
            if let Ok(saved) = st.load_comics(&account_id) {
                comics = saved;
            }
            if !defer_non_shelf {
                for comic in &comics {
                    if let Ok(Some(detail)) = st.load_detail(&account_id, &comic.id) {
                        details.insert(comic.id.clone(), detail);
                    }
                }
            }
        }

        let downloads = if defer_non_shelf {
            Vec::new()
        } else {
            store
                .as_ref()
                .and_then(|st| st.downloads(&account_id).ok())
                .unwrap_or_default()
        };

        let storage_usage_bytes = if defer_non_shelf {
            0
        } else {
            let db_bytes = store
                .as_ref()
                .and_then(|st| st.cached_storage_usage(&account_id).ok())
                .unwrap_or(0);
            db_bytes
                .saturating_add(dir_size_bytes(&config.data_dir.join("online-pages")))
                .saturating_add(dir_size_bytes(&config.data_dir.join("cover-thumbs")))
        };

        let prefs = load_preferences(store.as_ref(), &account_id);
        let mut frontlight =
            FrontlightControl::new(resolve_frontlight_capabilities(config.hw_profile()));
        frontlight.set_brightness(prefs.brightness);
        frontlight.set_warmth(prefs.warmth);

        let qr_status = if config.demo {
            i18n::text("eink_qr_demo_status")
        } else if config.offline {
            i18n::text("eink_qr_offline_status")
        } else {
            i18n::text("eink_qr_ready_status")
        };

        let mut state = Self {
            config,
            account_id,
            account_name,
            signed_in: false,
            store,
            comics,
            online_explore: Vec::new(),
            online_explore_by_tab: BTreeMap::new(),
            online_search: None,
            wallet_summary: None,
            pending_unlock_quote: None,
            details,
            cover_paths,
            episode_pages,
            downloads,
            prefs,
            frontlight,
            storage_usage_bytes,
            qr_payload: String::new(),
            qr_key: None,
            qr_status,
            qr_revision: 1,
            surface_geom,
            deferred_loaded: !defer_non_shelf,
        };

        if !defer_non_shelf {
            state.seed_demo_download_if_empty();
        }

        state
    }

    fn seed_demo_download_if_empty(&mut self) {
        if self.config.demo && self.downloads.is_empty() && !self.comics.is_empty() {
            let first = self.comics[0].clone();
            let ep = self
                .detail_for(&first.id)
                .and_then(|d| d.episodes.first().cloned());
            if let Some(ep) = ep {
                let total = self
                    .episode_pages
                    .get(&ep.id)
                    .map_or(8, |p| p.len() as u32);
                let rec = DownloadRecord {
                    id: format!("dl-{}-{}", first.id, ep.id),
                    comic_id: first.id.clone(),
                    episode_id: ep.id.clone(),
                    revision: "demo-v1".to_owned(),
                    title: ep.title.clone(),
                    comic_title: first.title.clone(),
                    status: DownloadStatus::Completed,
                    total_pages: total,
                    completed_pages: total,
                    bytes: 1_240_000,
                    error_code: None,
                    generation: 1,
                    priority: 1,
                    created_at: unix_now(),
                    updated_at: unix_now(),
                    retained: true,
                    refresh_source: false,
                    terminal_event: None,
                };
                self.persist_download(rec);
            }
        }
    }

    /// Complete deferred SQLite reads (per-comic details, downloads, and storage usage)
    /// after Frame #1 has been presented.
    pub fn finish_deferred_startup(&mut self) {
        if self.deferred_loaded {
            return;
        }
        self.deferred_loaded = true;
        if let Some(st) = self.store.as_ref() {
            for comic in &self.comics {
                if !self.details.contains_key(&comic.id)
                    && let Ok(Some(detail)) = st.load_detail(&self.account_id, &comic.id)
                {
                    self.details.insert(comic.id.clone(), detail);
                }
            }
            if let Ok(dl) = st.downloads(&self.account_id) {
                self.downloads = dl;
            }
        }
        self.storage_usage_bytes = self.compute_cache_usage_bytes();
        self.seed_demo_download_if_empty();
    }

    /// Total bytes used by clearable image caches (non-retained SQLite page receipts
    /// plus on-disk `online-pages/` and `cover-thumbs/` caches).
    pub fn compute_cache_usage_bytes(&self) -> u64 {
        let db_bytes = self
            .store
            .as_ref()
            .and_then(|st| st.cached_storage_usage(&self.account_id).ok())
            .unwrap_or(0);
        db_bytes
            .saturating_add(dir_size_bytes(&self.config.data_dir.join("online-pages")))
            .saturating_add(dir_size_bytes(&self.config.data_dir.join("cover-thumbs")))
    }

    /// Clear persisted non-retained `page_receipts`, unreferenced cached page objects,
    /// and on-disk transient image/thumbnail caches while keeping explicit downloads intact.
    pub fn clear_persisted_cache(&mut self) {
        if let Some(st) = self.store.as_mut() {
            if let Ok(removed) = st.clear_cached_page_receipts(&self.account_id) {
                let pages_dir = self
                    .config
                    .data_dir
                    .join("accounts")
                    .join(crate::image_integrity::sha256_hex(
                        self.account_id.as_bytes(),
                    ))
                    .join("pages");
                for receipt in removed {
                    if !receipt.file_name.is_empty()
                        && !receipt.file_name.contains('/')
                        && !receipt.file_name.contains('\\')
                        && !st
                            .page_object_referenced(&self.account_id, &receipt.file_name)
                            .unwrap_or(true)
                    {
                        let _ = fs::remove_file(pages_dir.join(&receipt.file_name));
                    }
                }
            }
            let _ = st.prune_reader_downloads(&self.account_id, &[]);
        }
        remove_dir_contents(&self.config.data_dir.join("online-pages"));
        remove_dir_contents(&self.config.data_dir.join("cover-thumbs"));
        self.storage_usage_bytes = self.compute_cache_usage_bytes();
    }

    pub fn save_preferences(&self) {
        let Some(st) = self.store.as_ref() else {
            return;
        };
        let mode_str = match self.prefs.reading_mode {
            ComicReadingMode::RightToLeft => "rtl",
            ComicReadingMode::LeftToRight => "ltr",
            ComicReadingMode::VerticalStrip => "vertical_strip",
            ComicReadingMode::DoubleSpread => "double_spread",
            ComicReadingMode::PanelSplit => "panel_split",
        };
        let _ = st.set_preference(&self.account_id, "eink_reading_mode", &mode_str);
        let _ = st.set_preference(&self.account_id, "eink_direction", &self.prefs.direction);
        let _ = st.set_preference(&self.account_id, "eink_fit", &self.prefs.fit);
        let _ = st.set_preference(&self.account_id, "eink_dither", &self.prefs.dither);
        let _ = st.set_preference(&self.account_id, "eink_smart_crop", &self.prefs.smart_crop);
        let _ = st.set_preference(&self.account_id, "eink_split_wide", &self.prefs.split_wide);
        let _ = st.set_preference(&self.account_id, "eink_contrast", &self.prefs.contrast);
        let _ = st.set_preference(&self.account_id, "eink_gamma", &self.prefs.gamma);
        let _ = st.set_preference(&self.account_id, "eink_sharpen", &self.prefs.sharpen);
        let _ = st.set_preference(
            &self.account_id,
            "eink_full_every",
            &self.prefs.full_refresh_every,
        );
        let _ = st.set_preference(
            &self.account_id,
            "eink_nav_full_refresh",
            &self.prefs.nav_full_refresh,
        );
        let _ = st.set_preference(
            &self.account_id,
            "eink_portrait_rotated_180",
            &self.prefs.portrait_rotated_180,
        );
        let _ = st.set_preference(&self.account_id, "eink_dark_mode", &self.prefs.dark_mode);
        let _ = st.set_preference(
            &self.account_id,
            "eink_sleep_cover",
            &self.prefs.sleep_cover_enabled,
        );
        let _ = st.set_preference(&self.account_id, "eink_keep_awake", &self.prefs.keep_awake);
        let _ = st.set_preference(
            &self.account_id,
            "eink_tap_cover_open_reader",
            &self.prefs.tap_cover_open_reader,
        );
        let tap_zone_name = match self.prefs.tap_zone_preset {
            TapZonePreset::StandardThreeZone => "std_three",
            TapZonePreset::AsymmetricRightHanded => "right_asym",
            TapZonePreset::FullScreenAdvance => "full_next",
            TapZonePreset::LShaped => "l_shaped",
            TapZonePreset::SwipeOnly => "swipe_only",
        };
        let _ = st.set_preference(&self.account_id, "eink_tap_zone", &tap_zone_name);
        let _ = st.set_preference(
            &self.account_id,
            "eink_shelf_show_progress",
            &self.prefs.shelf_show_progress,
        );
        let _ = st.set_preference(
            &self.account_id,
            "eink_shelf_show_badge",
            &self.prefs.shelf_show_badge,
        );
        let _ = st.set_preference(&self.account_id, "eink_brightness", &self.prefs.brightness);
        let _ = st.set_preference(&self.account_id, "eink_warmth", &self.prefs.warmth);
        let preset_name = match self.prefs.refresh_preset {
            RefreshPreset::HighQuality => "high_quality",
            RefreshPreset::Fast => "fast",
            RefreshPreset::KindleSwipe => "kindle",
            RefreshPreset::Normal => "normal",
        };
        let _ = st.set_preference(&self.account_id, "eink_refresh_preset", &preset_name);
    }

    pub fn save_reading_anchor(&mut self, session: &ReaderSession) {
        let now = unix_now();
        let mode = match self.prefs.reading_mode {
            ComicReadingMode::VerticalStrip => ReadingMode::Strip,
            ComicReadingMode::PanelSplit => ReadingMode::Panel,
            _ => ReadingMode::Page,
        };
        let anchor = ReadingAnchor {
            episode_id: session.episode_id.clone(),
            revision: "local".to_owned(),
            page_id: format!("p-{}", session.page_index),
            page_index: session.page_index,
            source_x: 0.0,
            source_y: 0.0,
            zoom_ratio: 1.0,
            rotation: self.surface_geom.rotation.degrees() as u16,
            mode,
            finished: session.page_index + 1 >= session.total_pages,
            updated_at: now,
        };
        if let Some(st) = self.store.as_ref() {
            let _ = st.save_anchor(&self.account_id, &session.comic_id, &anchor);
        }
        if let Some(comic) = self.comics.iter_mut().find(|c| c.id == session.comic_id) {
            comic.last_episode_id = Some(session.episode_id.clone());
            comic.last_read_at = now;
            if session.total_pages > 0 {
                let pct = (((session.page_index + 1) * 100) / session.total_pages).min(100) as u32;
                comic.progress = comic.progress.max(pct);
            }
            if let Some(st) = self.store.as_mut() {
                let _ = st.save_comic(&self.account_id, comic);
            }
        }
    }

    pub fn load_reading_anchor(&self, comic_id: &str) -> Option<ReadingAnchor> {
        self.store
            .as_ref()
            .and_then(|st| st.load_anchor(&self.account_id, comic_id).ok().flatten())
    }

    pub fn apply_synced_comics(&mut self, incoming: Vec<Comic>) {
        if incoming.is_empty() {
            return;
        }
        for comic in incoming {
            if let Some(slot) = self.comics.iter_mut().find(|c| c.id == comic.id) {
                *slot = comic.clone();
            } else {
                self.comics.push(comic.clone());
            }
            if let Some(st) = self.store.as_mut() {
                let _ = st.save_comic(&self.account_id, &comic);
            }
        }
    }

    pub fn apply_detail(&mut self, detail: ComicDetail) {
        let id = detail.comic.id.clone();
        if let Some(st) = self.store.as_mut() {
            let _ = st.save_detail(&self.account_id, &detail);
        }
        self.details.insert(id, detail);
    }

    pub fn toggle_favorite(&mut self, comic_id: &str) -> bool {
        let mut now_fav = false;
        if let Some(comic) = self.comics.iter_mut().find(|c| c.id == comic_id) {
            comic.favorite = !comic.favorite;
            now_fav = comic.favorite;
            if let Some(st) = self.store.as_mut() {
                let _ = st.save_comic(&self.account_id, comic);
            }
        }
        if let Some(detail) = self.details.get_mut(comic_id) {
            detail.comic.favorite = now_fav;
        }
        now_fav
    }

    pub fn persist_download(&mut self, record: DownloadRecord) {
        if let Some(st) = self.store.as_ref() {
            let _ = st.save_download(&self.account_id, &record);
        }
        if let Some(slot) = self.downloads.iter_mut().find(|d| d.id == record.id) {
            *slot = record;
        } else {
            self.downloads.insert(0, record);
        }
    }

    pub fn queue_episode_download(&mut self, comic: &Comic, episode: &Episode) -> DownloadRecord {
        let pages = self
            .episode_pages
            .get(&episode.id)
            .map_or(10, |p| p.len() as u32);
        let status = if self.config.demo {
            DownloadStatus::Completed
        } else {
            DownloadStatus::Queued
        };
        let completed_pages = if status == DownloadStatus::Completed {
            pages
        } else {
            0
        };
        let rec = DownloadRecord {
            id: format!("dl-{}-{}", comic.id, episode.id),
            comic_id: comic.id.clone(),
            episode_id: episode.id.clone(),
            revision: "local".to_owned(),
            title: episode.title.clone(),
            comic_title: comic.title.clone(),
            status,
            total_pages: pages,
            completed_pages,
            bytes: u64::from(completed_pages) * 145_000,
            error_code: None,
            generation: 1,
            priority: 1,
            created_at: unix_now(),
            updated_at: unix_now(),
            retained: true,
            refresh_source: false,
            terminal_event: None,
        };
        self.persist_download(rec.clone());
        rec
    }

    pub fn is_comic_downloaded(&self, comic_id: &str) -> bool {
        self.downloads
            .iter()
            .any(|d| d.comic_id == comic_id && d.status == DownloadStatus::Completed)
    }

    pub fn is_episode_downloaded(&self, comic_id: &str, episode_id: &str) -> bool {
        self.downloads.iter().any(|d| {
            d.comic_id == comic_id
                && d.episode_id == episode_id
                && d.status == DownloadStatus::Completed
        })
    }

    pub fn episode_download_progress(&self, comic_id: &str, episode_id: &str) -> Option<f32> {
        self.downloads.iter().find_map(|d| {
            if d.comic_id == comic_id
                && d.episode_id == episode_id
                && matches!(d.status, DownloadStatus::Running | DownloadStatus::Queued)
                && d.total_pages > 0
            {
                Some((d.completed_pages as f32 / d.total_pages as f32).clamp(0.0, 1.0))
            } else {
                None
            }
        })
    }

    pub fn remove_episode_download(&mut self, comic_id: &str, episode_id: &str) -> bool {
        let mut removed = false;
        let now = unix_now();
        for rec in &mut self.downloads {
            if rec.comic_id == comic_id
                && rec.episode_id == episode_id
                && rec.status != DownloadStatus::Cancelled
            {
                rec.status = DownloadStatus::Cancelled;
                rec.updated_at = now;
                removed = true;
                if let Some(st) = self.store.as_ref() {
                    let _ = st.update_download_state(
                        &self.account_id,
                        &rec.id,
                        DownloadStatus::Cancelled,
                        None,
                        now,
                    );
                }
            }
        }
        removed
    }

    pub fn toggle_download_pause(&mut self, task_id: &str) -> Option<bool> {
        let mut paused_now = None;
        if let Some(rec) = self.downloads.iter_mut().find(|d| d.id == task_id) {
            rec.status = match rec.status {
                DownloadStatus::Queued | DownloadStatus::Running => {
                    paused_now = Some(true);
                    DownloadStatus::Paused
                }
                DownloadStatus::Paused | DownloadStatus::Failed => {
                    paused_now = Some(false);
                    DownloadStatus::Queued
                }
                other => other,
            };
            rec.updated_at = unix_now();
            if let Some(st) = self.store.as_ref() {
                let _ = st.update_download_state(
                    &self.account_id,
                    &rec.id,
                    rec.status,
                    None,
                    rec.updated_at,
                );
            }
        }
        paused_now
    }

    pub fn cancel_download(&mut self, task_id: &str) {
        if let Some(rec) = self.downloads.iter_mut().find(|d| d.id == task_id) {
            rec.status = DownloadStatus::Cancelled;
            rec.updated_at = unix_now();
            if let Some(st) = self.store.as_ref() {
                let _ = st.update_download_state(
                    &self.account_id,
                    &rec.id,
                    DownloadStatus::Cancelled,
                    None,
                    rec.updated_at,
                );
            }
        }
    }

    pub fn refresh_offline_qr_preview(&mut self) {
        self.qr_revision = self.qr_revision.saturating_add(1);
        self.qr_key = None;
        self.qr_payload = format!(
            "https://manga.bilibili.com/login?client=bilicomics-eink&rev={}&ts={}",
            self.qr_revision,
            unix_now()
        );
        self.qr_status = if self.config.demo {
            i18n::text("eink_qr_demo_status")
        } else {
            i18n::text("eink_qr_offline_status")
        };
    }

    pub fn filtered_shelf_comics(&self, filter: ShelfFilter, sort: ShelfSort) -> Vec<Comic> {
        let mut items: Vec<Comic> = self
            .comics
            .iter()
            .filter(|c| match filter {
                ShelfFilter::All => true,
                ShelfFilter::Reading => c.progress > 0 && !c.finished,
                ShelfFilter::Downloaded => self.is_comic_downloaded(&c.id),
                ShelfFilter::Favorites => c.favorite,
            })
            .cloned()
            .collect();

        match sort {
            ShelfSort::Recent => {
                items.sort_by(|a, b| {
                    b.last_read_at
                        .cmp(&a.last_read_at)
                        .then_with(|| b.updated_at.cmp(&a.updated_at))
                        .then_with(|| a.title.cmp(&b.title))
                });
            }
            ShelfSort::Title => {
                items.sort_by(|a, b| a.title.cmp(&b.title));
            }
            ShelfSort::Progress => {
                items.sort_by(|a, b| {
                    b.progress
                        .cmp(&a.progress)
                        .then_with(|| a.title.cmp(&b.title))
                });
            }
            ShelfSort::Updated => {
                items.sort_by(|a, b| {
                    b.updated_at
                        .cmp(&a.updated_at)
                        .then_with(|| a.title.cmp(&b.title))
                });
            }
        }
        items
    }

    pub fn explore_comics(&self, tab: ExploreTab) -> Vec<Comic> {
        if let Some(tab_items) = self.online_explore_by_tab.get(&tab)
            && !tab_items.is_empty()
        {
            return tab_items.clone();
        }
        let source = if !self.online_explore.is_empty() {
            &self.online_explore
        } else {
            &self.comics
        };
        let mut items: Vec<Comic> = source
            .iter()
            .filter(|c| match tab {
                ExploreTab::All => true,
                ExploreTab::Hot => c.favorite || c.chapter_count >= 10,
                ExploreTab::Completed => c.finished,
                ExploreTab::New => !c.finished,
            })
            .cloned()
            .collect();
        if items.is_empty() {
            items = source.clone();
        }
        items
    }

    pub fn search_comics(&self, query: &str) -> Vec<Comic> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return self.comics.clone();
        }
        if let Some((ref q, ref results)) = self.online_search
            && q == trimmed
        {
            return results.clone();
        }
        let needle = trimmed.to_ascii_lowercase();
        self.comics
            .iter()
            .chain(self.online_explore.iter())
            .filter(|c| {
                c.title.to_ascii_lowercase().contains(&needle)
                    || c.author.to_ascii_lowercase().contains(&needle)
                    || c.genre.to_ascii_lowercase().contains(&needle)
                    || c.description.to_ascii_lowercase().contains(&needle)
            })
            .cloned()
            .collect()
    }

    pub fn has_persisted_detail(&self, comic_id: &str) -> bool {
        if self.details.contains_key(comic_id) {
            return true;
        }
        self.store
            .as_ref()
            .and_then(|st| st.load_detail(&self.account_id, comic_id).ok().flatten())
            .is_some()
    }

    pub fn detail_for(&self, comic_id: &str) -> Option<ComicDetail> {
        if let Some(detail) = self.details.get(comic_id) {
            return Some(detail.clone());
        }
        if let Some(st) = self.store.as_ref()
            && let Ok(Some(detail)) = st.load_detail(&self.account_id, comic_id)
        {
            return Some(detail);
        }
        let comic = self
            .comics
            .iter()
            .chain(self.online_explore.iter())
            .chain(
                self.online_search
                    .as_ref()
                    .into_iter()
                    .flat_map(|(_, v)| v.iter()),
            )
            .find(|c| c.id == comic_id)?
            .clone();
        Some(ComicDetail {
            comic: comic.clone(),
            episodes: vec![Episode {
                id: format!("{}-ep1", comic.id),
                comic_id: comic.id,
                title: i18n::format("common_chapter", &[("episode", "1".to_owned())]),
                short_title: "1".to_owned(),
                order: 1.0,
                access: EpisodeAccess::Free,
                expires_at: None,
                pay_gold: None,
                read: false,
                extra: serde_json::Value::Null,
            }],
            extra: serde_json::Value::Null,
        })
    }

    pub fn build_reader_session(
        &self,
        comic_id: &str,
        episode_index: Option<usize>,
    ) -> Option<ReaderSession> {
        let detail = self.detail_for(comic_id)?;
        let anchor = self.load_reading_anchor(comic_id);
        let ep_idx = episode_index
            .or_else(|| {
                anchor
                    .as_ref()
                    .and_then(|a| detail.episodes.iter().position(|e| e.id == a.episode_id))
            })
            .unwrap_or(0)
            .min(detail.episodes.len().saturating_sub(1));

        let episode = detail.episodes.get(ep_idx)?;
        let local_paths = self
            .episode_pages
            .get(&episode.id)
            .cloned()
            .unwrap_or_default();
        let stored_index = self
            .store
            .as_ref()
            .and_then(|st| st.load_index(&self.account_id, &episode.id, None).ok().flatten());
        let index_len = stored_index.as_ref().map_or(0, |idx| idx.images.len());
        let total_pages = if !self.config.demo && index_len > 0 {
            index_len.max(local_paths.len())
        } else {
            local_paths.len().max(index_len).max(12)
        };
        let mut page_paths: Vec<Option<PathBuf>> = local_paths.into_iter().map(Some).collect();
        if page_paths.len() < total_pages {
            page_paths.resize(total_pages, None);
        }
        let mut page_dims = vec![(0u32, 0u32); total_pages];
        if let Some(ref idx) = stored_index {
            for (pos, desc) in idx.images.iter().enumerate() {
                let slot = if desc.index < page_dims.len() && page_dims[desc.index] == (0, 0) {
                    desc.index
                } else if pos < page_dims.len() {
                    pos
                } else {
                    continue;
                };
                if desc.width > 0 && desc.height > 0 {
                    page_dims[slot] = (desc.width, desc.height);
                }
            }
        }
        for (idx, path_opt) in page_paths.iter().enumerate() {
            if page_dims[idx] == (0, 0)
                && let Some(path) = path_opt
                && let Ok((w, h)) = kindle_imaging::probe_image_dimensions_file(path)
                && w > 0
                && h > 0
            {
                page_dims[idx] = (w, h);
            }
        }
        let page_index = anchor
            .filter(|a| a.episode_id == episode.id && episode_index.is_none())
            .map_or(0, |a| a.page_index.min(total_pages.saturating_sub(1)));

        Some(ReaderSession {
            comic_id: detail.comic.id,
            comic_title: detail.comic.title,
            episode_id: episode.id.clone(),
            episode_title: if episode.title.is_empty() {
                i18n::format("common_chapter", &[("episode", episode.short_title.clone())])
            } else {
                episode.title.clone()
            },
            episode_index: ep_idx,
            page_index,
            total_pages,
            page_paths,
            page_dims,
        })
    }
}

fn load_preferences(store: Option<&Store>, account: &str) -> EinkPreferences {
    let mut prefs = EinkPreferences::default();
    let Some(st) = store else {
        return prefs;
    };
    if let Ok(Some(dir)) = st.preference::<PageDirection>(account, "eink_direction") {
        prefs.direction = dir;
        prefs.reading_mode = match dir {
            PageDirection::RightToLeft => ComicReadingMode::RightToLeft,
            PageDirection::LeftToRight => ComicReadingMode::LeftToRight,
        };
    }
    if let Ok(Some(mode)) = st.preference::<String>(account, "eink_reading_mode") {
        prefs.reading_mode = match mode.as_str() {
            "ltr" => ComicReadingMode::LeftToRight,
            "vertical_strip" => ComicReadingMode::VerticalStrip,
            "double_spread" => ComicReadingMode::DoubleSpread,
            "panel_split" => ComicReadingMode::PanelSplit,
            _ => ComicReadingMode::RightToLeft,
        };
    }
    if let Ok(Some(fit)) = st.preference::<FitMode>(account, "eink_fit") {
        prefs.fit = fit;
    }
    if let Ok(Some(dither)) = st.preference::<SpatialDither>(account, "eink_dither") {
        prefs.dither = dither;
    }
    if let Ok(Some(smart_crop)) = st.preference::<bool>(account, "eink_smart_crop") {
        prefs.smart_crop = smart_crop;
    }
    if let Ok(Some(split_wide)) = st.preference::<bool>(account, "eink_split_wide") {
        prefs.split_wide = split_wide;
    }
    if let Ok(Some(contrast)) = st.preference::<i32>(account, "eink_contrast") {
        prefs.contrast = contrast.clamp(-100, 100);
    }
    if let Ok(Some(gamma)) = st.preference::<f32>(account, "eink_gamma")
        && gamma.is_finite()
    {
        prefs.gamma = gamma.clamp(0.5, 2.0);
    }
    if let Ok(Some(sharpen)) = st.preference::<f32>(account, "eink_sharpen")
        && sharpen.is_finite()
    {
        prefs.sharpen = sharpen.clamp(0.0, 2.0);
    }
    if let Ok(Some(every)) = st.preference::<u32>(account, "eink_full_every") {
        prefs.full_refresh_every = every.min(20);
    }
    if let Ok(Some(nav_full)) = st.preference::<bool>(account, "eink_nav_full_refresh") {
        prefs.nav_full_refresh = nav_full;
    }
    if let Ok(Some(rot180)) = st.preference::<bool>(account, "eink_portrait_rotated_180") {
        prefs.portrait_rotated_180 = rot180;
    }
    if let Ok(Some(dark)) = st.preference::<bool>(account, "eink_dark_mode") {
        prefs.dark_mode = dark;
    }
    if let Ok(Some(cover)) = st.preference::<bool>(account, "eink_sleep_cover") {
        prefs.sleep_cover_enabled = cover;
    }
    if let Ok(Some(awake)) = st.preference::<bool>(account, "eink_keep_awake") {
        prefs.keep_awake = awake;
    }
    if let Ok(Some(tap_read)) = st.preference::<bool>(account, "eink_tap_cover_open_reader") {
        prefs.tap_cover_open_reader = tap_read;
    }
    if let Ok(Some(tz)) = st.preference::<String>(account, "eink_tap_zone") {
        prefs.tap_zone_preset = match tz.as_str() {
            "right_asym" => TapZonePreset::AsymmetricRightHanded,
            "full_next" => TapZonePreset::FullScreenAdvance,
            "l_shaped" => TapZonePreset::LShaped,
            "swipe_only" => TapZonePreset::SwipeOnly,
            _ => TapZonePreset::StandardThreeZone,
        };
    }
    if let Ok(Some(show_prog)) = st.preference::<bool>(account, "eink_shelf_show_progress") {
        prefs.shelf_show_progress = show_prog;
    }
    if let Ok(Some(show_badge)) = st.preference::<bool>(account, "eink_shelf_show_badge") {
        prefs.shelf_show_badge = show_badge;
    }
    if let Ok(Some(b)) = st.preference::<u8>(account, "eink_brightness") {
        prefs.brightness = b.min(24);
    }
    if let Ok(Some(w)) = st.preference::<u8>(account, "eink_warmth") {
        prefs.warmth = w.min(24);
    }
    if let Ok(Some(preset)) = st.preference::<String>(account, "eink_refresh_preset") {
        prefs.refresh_preset = match preset.as_str() {
            "high_quality" => RefreshPreset::HighQuality,
            "fast" => RefreshPreset::Fast,
            "kindle" => RefreshPreset::KindleSwipe,
            _ => RefreshPreset::Normal,
        };
    }
    prefs
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(current) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn remove_dir_contents(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

fn build_builtin_offline_catalog() -> (Vec<Comic>, BTreeMap<String, ComicDetail>) {
    let entries = [
        ("demo-1", "Ink Sea Chronicles", "Lin Xi", "Fantasy / Adventure", 24, 42, true, false),
        ("demo-2", "Chang'an Night Tales", "Gu Qing", "Mystery / Historical", 18, 80, true, true),
        ("demo-3", "Star Dome Voyages", "Shen Zhou", "Sci-Fi / Action", 36, 15, false, false),
        ("demo-4", "Mountain & Sea Scroll", "Lu Bai", "Mythology / Art", 12, 0, true, false),
        ("demo-5", "Frost City Journal", "Xu Mo", "Slice of Life", 16, 100, false, true),
        ("demo-6", "Azure Blade Record", "Jiang Chuan", "Wuxia / Drama", 40, 25, true, false),
        ("demo-7", "Deep Space Echo", "Zhou Yao", "Sci-Fi / Thriller", 20, 60, false, false),
        ("demo-8", "Paper & Ink Days", "Su Jin", "Campus / Growth", 14, 0, false, true),
    ];
    let mut comics = Vec::new();
    let mut details = BTreeMap::new();
    for (idx, (id, title, author, genre, chapters, prog, fav, finished)) in
        entries.iter().enumerate()
    {
        let comic = Comic {
            id: (*id).to_owned(),
            title: (*title).to_owned(),
            author: (*author).to_owned(),
            cover_url: String::new(),
            description: format!("{title} - {genre}"),
            genre: (*genre).to_owned(),
            latest_episode_id: Some(format!("{id}-ep{chapters}")),
            latest_episode_title: i18n::format("common_chapter", &[("episode", chapters.to_string())]),
            latest_order: f64::from(*chapters),
            chapter_count: *chapters,
            progress: *prog,
            favorite: *fav,
            finished: *finished,
            updated_at: 1_700_000_000 + (idx as i64) * 1000,
            last_episode_id: if *prog > 0 {
                Some(format!("{id}-ep1"))
            } else {
                None
            },
            last_read_at: if *prog > 0 {
                1_700_010_000 + (idx as i64) * 100
            } else {
                0
            },
            extra: serde_json::Value::Null,
        };
        let episodes: Vec<Episode> = (1..=(*chapters).min(12))
            .map(|ep| Episode {
                id: format!("{id}-ep{ep}"),
                comic_id: (*id).to_owned(),
                title: i18n::format("common_chapter", &[("episode", ep.to_string())]),
                short_title: ep.to_string(),
                order: f64::from(ep),
                access: EpisodeAccess::Free,
                expires_at: None,
                pay_gold: None,
                read: ep <= (*prog / 15),
                extra: serde_json::Value::Null,
            })
            .collect();
        details.insert(
            (*id).to_owned(),
            ComicDetail {
                comic: comic.clone(),
                episodes,
                extra: serde_json::Value::Null,
            },
        );
        comics.push(comic);
    }
    (comics, details)
}
