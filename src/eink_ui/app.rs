//! Complete zero-Slint `EinkApp` implementation for BiliComics on Kindle Scribe
//! (KS1, 930x1240 / 1860x2480) and Kindle Paperwhite 6 (KPW6, 636x848 / 1272x1696).
//!
//! Aligned with the Kindle Suite Design System (`kindle-app-shell`,
//! `kindle-reader-kit`, `kindle-eink-ui`), powered by `kindle-comic-kit`
//! (`ComicReaderController`, `ComicPrefetchPipeline`, `CoverThumbStore`),
//! `crate::i18n` strict App-injected localization (D1=C), and
//! `BackendWorkerHandle` for non-blocking BiliComics online API & downloads.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kindle_app_shell::{
    AppKind, ConfirmDialogModel, DetailCatalogContent, FULL_REFRESH_INTERVALS, QrActionButton,
    QrActionCardModel, SearchBodyState, SearchPageModel, SearchResultItem, SettingRow,
    SettingsGroup, SettingsPageModel, SharedSettingsState, ShelfCardItem, ShelfMoreMenuModel,
    ShelfPageModel, ShelfSort, ShellHeader, ShellNavTab, SleepCoverModel, TransferQueueItem,
    ValueKind, WorkDetailModel, build_shared_settings_groups, index_to_refresh_preset,
    render_confirm_dialog, render_cover_grid, render_qr_action_card, render_search_page,
    render_settings_page, render_shelf_page, render_shell_frame, render_sleep_cover,
    render_tap_zone_dialog, render_toast_overlay_at, render_transfer_queue,
    render_work_detail_page, search_results_per_page, shelf_grid_dims, shelf_items_per_page,
};
use kindle_comic_kit::{
    ComicAction, ComicFitMode, ComicReaderController, ComicViewportOutcome, PreparedComicPage,
    ReaderTurnIntent, ReadingMode, SpreadOptions, VerticalStripState,
};
use kindle_eink_ui::{
    AdmissionPolicy, Align, AppContext, AppProxy, BoxStyle, ChapterRowModel, ChapterTrailing,
    Edges, EinkApp, EpisodeCellModel, Gesture, GrayImageRef, HeaderAction, HeaderPager, IconId,
    JumpPageEntry, Justify, KeyboardAction, KeyboardOutcome, LayoutStyle, NodeId, PopoverItem,
    RefreshIntent, Rotation, SelectionBarModel, Size, SurfaceClass, SurfaceGeometry, TextAlign,
    TextInputState, TextStyle, Ui, chapter_row, empty_state, tab_strip_styled, touch_keyboard,
};
use kindle_hw::gestures::TapZonePreset;
use kindle_hw::refresh_policy::RefreshPreset;
use kindle_hw::status::{SystemStatusProvider, SystemStatusSnapshot};
use kindle_ime::ImeController;
use kindle_reader_kit::{
    ComicControlState, ComicDirection, ComicLayoutMode, ControlProfile, NavigationRequest,
    PageScene, PanelActionButton, PanelRow, ReaderAction, ReaderAppConfig, ReaderAppTab,
    ReaderContentStatus, ReaderController, ReaderDrawerState, ReaderDrawerTab, ReaderPanelTab,
    ReaderRenderExtras, TocItem, is_toc_tab_active, render_reader_view, render_reader_view_mapped,
};

use crate::domain::{Comic, EpisodeAccess};
use crate::eink_ui::backend_worker::{BackendCommand, BackendEvent, BackendWorkerHandle};
use crate::eink_ui::imaging::{
    ComicImageOptions, INTERACTIVE_PAGE_WAIT, MangaImagePipeline, SYNC_PAGE_WAIT,
    next_image_generation, render_qr_image, synthetic_manga_page,
};
use crate::eink_ui::state::{
    AppConfig, CoreState, DetailFilter, ExploreTab, ReaderOverlay, ReaderSession, Screen,
    ShelfFilter, UnlockQuoteState,
};
use crate::i18n;
use crate::input::bundled_dictionary_in;
use crate::reader::{FitMode, PageDirection, SpatialDither};
use crate::store::DownloadStatus;

const TOAST_TIMER_ID: u64 = 100;
const PAGE_LOAD_POLL_TIMER_ID: u64 = 101;
const COVER_REFRESH_TIMER_ID: u64 = 102;
const PAGE_LOAD_POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_PENDING_PAGE_POLLS: u16 = 60;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchFieldTarget {
    Catalog,
}

/// All user, backend, and lifecycle actions handled by [`BiliEinkApp`].
#[derive(Clone, Debug, PartialEq)]
pub enum BiliAction {
    Navigate(Screen),
    NavigateBack,
    // Shelf
    SetShelfFilter(ShelfFilter),
    ToggleSortPopover,
    SetShelfSort(ShelfSort),
    ToggleShelfShowProgress,
    ToggleShelfShowBadge,
    ToggleShelfFilterOverflow,
    ShelfPage(i32),
    SetShelfPage(usize),
    FlushCoverRefresh,
    ToggleShelfJump,
    SetShelfJumpGroup(usize),
    // Recommend & Rank
    SetExploreTab(ExploreTab),
    ExplorePage(i32),
    SetRankTab(ExploreTab),
    RankPage(i32),
    // Search & IME
    FocusSearch,
    ClearSearch,
    ClearRecentQueries,
    ApplyRecentQuery(String),
    SetSearchPage(usize),
    ToggleSearchJump,
    SetSearchJumpGroup(usize),
    ImeKey(KeyboardAction),
    // Comic Detail & Batch Cache
    OpenDetail(String),
    SetDetailFilter(DetailFilter),
    ToggleDetailSort,
    DetailEpisodePage(i32),
    SetDetailEpisodePage(usize),
    ToggleDetailJump,
    SetDetailJumpGroup(usize),
    ToggleDetailSynopsisModal,
    ToggleDetailBatchMode,
    ToggleDetailBatchEpisode(String),
    DetailBatchSelectPageAll,
    DetailBatchCacheSelected,
    DetailBatchDeleteSelected,
    ToggleFavorite(String),
    DownloadComic(String),
    // Reader
    OpenReader {
        comic_id: String,
        episode_index: Option<usize>,
    },
    Reader(ReaderAction),
    ReaderNextPage,
    ReaderPrevPage,
    ReaderToggleChrome,
    ReaderSetOverlay(ReaderOverlay),
    ReaderSelectEpisode(usize),
    ReaderEpisodePage(i32),
    SetReadingMode(ReadingMode),
    SetPageDirection(PageDirection),
    SetFitMode(FitMode),
    SetSpatialDither(SpatialDither),
    ToggleSmartCrop,
    ToggleSplitWide,
    SetZoom(u16),
    // Settings & Hardware
    SelectSettingsGroup(usize),
    CloseSettingsGroup,
    SelectRefreshPresetIndex(usize),
    SelectFullRefreshIndex(usize),
    ToggleNavFullRefresh,
    TogglePortrait180,
    ToggleKeepAwake,
    OpenTapZonesDialog,
    SelectTapZonePreset(TapZonePreset),
    ImportLocalComics,
    OpenClearCacheDialog,
    ConfirmClearCache,
    OpenLogoutDialog,
    OpenExitDialog,
    CloseSettingsDialogs,
    SetBrightness(u8),
    SetWarmth(u8),
    SetFrontlightPreset(u8, u8),
    SetRefreshPreset(RefreshPreset),
    SetFullRefreshEvery(u32),
    ManualCleanFlash,
    ToggleDarkMode,
    // Downloads
    ToggleDownloadPause(String),
    CancelDownload(String),
    DownloadsPage(i32),
    // Auth & Session
    RefreshQr,
    RefreshSession,
    LoadWallet,
    SyncShelf,
    SignOut,
    ToggleSleepCover,
    ToggleTapCoverOpenReader,
    ClearImageCache,
    WarmVisibleCovers,
    FlushReadingProgress,
    EnterSleepCover,
    ExitSleepCover,
    SyncGeometry(SurfaceGeometry),
    PollPendingPage,
    Backend(BackendEvent),
    DismissToast,
    Quit,
    Noop,
}

/// Zero-Slint native E-ink manga application implementing [`EinkApp`].
pub struct BiliEinkApp {
    pub core: CoreState,
    pub pipeline: MangaImagePipeline,
    pub backend: BackendWorkerHandle,
    pub reader_ctrl: ComicReaderController,
    pub unified_reader: ReaderController,
    pub screen: Screen,
    pub return_screen: Screen,
    pub nav_back_stack: Vec<Screen>,

    // Cached B1 status bar provider & snapshot.
    pub status_provider: SystemStatusProvider,
    pub status_snapshot: SystemStatusSnapshot,

    // Shelf state
    pub shelf_filter: ShelfFilter,
    pub shelf_sort: ShelfSort,
    pub sort_popover_open: bool,
    pub shelf_filter_overflow_open: bool,
    pub shelf_page: usize,
    pub shelf_jump_open: bool,
    pub shelf_jump_group: usize,

    // Recommend & Rank state
    pub explore_tab: ExploreTab,
    pub explore_page: usize,
    pub rank_tab: ExploreTab,
    pub rank_page: usize,

    // Search & IME state
    pub search_input: TextInputState,
    pub ime: ImeController<SearchFieldTarget>,
    pub recent_queries: Vec<String>,
    pub search_page: usize,
    pub search_jump_open: bool,
    pub search_jump_group: usize,

    // Comic Detail & Batch Cache state
    pub selected_comic_id: Option<String>,
    pub detail_filter: DetailFilter,
    pub detail_sort_asc: bool,
    pub detail_episode_page: usize,
    pub detail_jump_open: bool,
    pub detail_jump_group: usize,
    pub detail_synopsis_open: bool,
    pub detail_batch_mode: bool,
    pub detail_batch_selected: BTreeSet<String>,

    // Settings state
    pub settings_active_group: Option<usize>,
    pub show_tap_zones_dialog: bool,
    pub show_clear_cache_dialog: bool,
    pub show_logout_dialog: bool,
    pub show_exit_dialog: bool,
    pub font_source_label: String,

    // Reader state
    pub reader: Option<ReaderSession>,
    pub current_page_image: Option<GrayImageRef>,
    pub current_scene: Option<PageScene>,
    pub current_prepared: Option<Arc<PreparedComicPage>>,
    pub last_turn_was_warm: bool,
    pub async_page_loading: bool,
    pub pending_reader_page: Option<(String, usize)>,
    pending_poll_attempts: u16,
    pub reader_chrome_visible: bool,
    pub reader_overlay: ReaderOverlay,
    pub reader_episode_page: usize,

    // Downloads, QR & transient state
    pub downloads_page: usize,
    pub qr_image: Option<GrayImageRef>,
    pub anchor_dirty: bool,
    pub toast_message: Option<String>,
    pub covers_warmed: bool,
}

impl Drop for BiliEinkApp {
    fn drop(&mut self) {
        self.flush_reading_progress();
    }
}

impl BiliEinkApp {
    pub fn new(config: AppConfig, surface_geom: SurfaceGeometry) -> Self {
        let initial_screen = config.initial_screen;
        let data_dir = config.data_dir.clone();
        let offline = config.offline || config.demo;
        let core = CoreState::load(config, surface_geom);
        // Defer search placeholder text until Search opens so Frame #1 skips
        // non-shelf string allocations.
        let search_input =
            TextInputState::new("").with_policy(AdmissionPolicy::search_query(64, 32));
        let selected_comic_id = core.comics.first().map(|c| c.id.clone());

        let is_scribe = core.config.device.is_scribe();
        let cover_thumb_dir = core.config.data_dir.join("cover-thumbs");
        let comic_opts = ComicImageOptions {
            smart_crop: core.prefs.smart_crop,
            contrast: core.prefs.contrast,
            gamma: core.prefs.gamma,
            sharpen: core.prefs.sharpen,
        };
        let pipeline = MangaImagePipeline::new_with_options(
            cover_thumb_dir,
            surface_geom,
            core.prefs.fit,
            core.prefs.dither,
            core.prefs.dark_mode,
            comic_opts,
            is_scribe,
        );
        let (log_w, log_h) = surface_geom.logical_size();
        let mut reader_ctrl = ComicReaderController::new(core.prefs.reading_mode, log_w, log_h);
        reader_ctrl.set_tap_zone_preset(core.prefs.tap_zone_preset);
        let unified_reader = Self::build_unified_reader("", "", &core);
        let backend = BackendWorkerHandle::new(data_dir, offline);

        let mut status_provider = SystemStatusProvider::new();
        let status_snapshot = status_provider.snapshot(Instant::now());

        let mut app = Self {
            core,
            pipeline,
            backend,
            reader_ctrl,
            unified_reader,
            screen: Screen::Shelf,
            return_screen: Screen::Shelf,
            nav_back_stack: Vec::new(),
            status_provider,
            status_snapshot,
            shelf_filter: ShelfFilter::All,
            shelf_sort: ShelfSort::Recent,
            sort_popover_open: false,
            shelf_filter_overflow_open: false,
            shelf_page: 1,
            shelf_jump_open: false,
            shelf_jump_group: 1,
            explore_tab: ExploreTab::All,
            explore_page: 1,
            rank_tab: ExploreTab::Hot,
            rank_page: 1,
            search_input,
            ime: ImeController::new(),
            recent_queries: Vec::new(),
            search_page: 1,
            search_jump_open: false,
            search_jump_group: 1,
            selected_comic_id,
            detail_filter: DetailFilter::All,
            detail_sort_asc: true,
            detail_episode_page: 1,
            detail_jump_open: false,
            detail_jump_group: 1,
            detail_synopsis_open: false,
            detail_batch_mode: false,
            detail_batch_selected: BTreeSet::new(),
            settings_active_group: None,
            show_tap_zones_dialog: false,
            show_clear_cache_dialog: false,
            show_logout_dialog: false,
            show_exit_dialog: false,
            font_source_label: String::new(),
            reader: None,
            current_page_image: None,
            current_scene: None,
            current_prepared: None,
            last_turn_was_warm: false,
            async_page_loading: false,
            pending_reader_page: None,
            pending_poll_attempts: 0,
            reader_chrome_visible: false,
            reader_overlay: ReaderOverlay::None,
            reader_episode_page: 1,
            downloads_page: 1,
            qr_image: None,
            anchor_dirty: false,
            toast_message: None,
            covers_warmed: initial_screen != Screen::Shelf,
        };

        // Defer shelf cover disk I/O until WarmVisibleCovers (16 ms after Frame #1)
        // so Frame #1 paints the shelf immediately without blocking on eMMC reads.
        if initial_screen != Screen::Shelf {
            app.prewarm_cached_shelf_covers();
        }
        app.apply_initial_screen(initial_screen);
        app
    }

    pub fn set_font_source_label(&mut self, label: impl Into<String>) {
        self.font_source_label = label.into();
    }

    fn refresh_status_snapshot(&mut self) {
        self.status_snapshot = self.status_provider.snapshot(Instant::now());
    }

    fn fit_mode_to_comic_fit(fit: FitMode) -> ComicFitMode {
        match fit {
            FitMode::Width => ComicFitMode::FitWidth,
            FitMode::Height => ComicFitMode::Cover,
            FitMode::Page | FitMode::Original => ComicFitMode::WholePage,
        }
    }

    fn comic_fit_to_fit_mode(fit: ComicFitMode) -> FitMode {
        match fit {
            ComicFitMode::WholePage => FitMode::Page,
            ComicFitMode::FitWidth => FitMode::Width,
            ComicFitMode::Cover => FitMode::Height,
        }
    }

    fn comic_control_from_prefs(core: &CoreState) -> ComicControlState {
        let layout_mode = match core.prefs.reading_mode {
            ReadingMode::VerticalStrip => ComicLayoutMode::VerticalStrip,
            ReadingMode::PanelSplit => ComicLayoutMode::PanelSplit,
            ReadingMode::LeftToRight | ReadingMode::RightToLeft | ReadingMode::DoubleSpread => {
                ComicLayoutMode::Single
            }
        };
        let direction = match core.prefs.direction {
            PageDirection::RightToLeft => ComicDirection::Rtl,
            PageDirection::LeftToRight => ComicDirection::Ltr,
        };
        ComicControlState {
            layout_mode,
            direction,
            fit_mode: Self::fit_mode_to_comic_fit(core.prefs.fit),
            smart_crop: core.prefs.smart_crop,
            split_wide: core.prefs.split_wide,
            contrast: core.prefs.contrast,
            gamma: core.prefs.gamma,
            sharpen: core.prefs.sharpen,
            dither: core.prefs.dither.to_imaging(),
            zoom: 1.0,
        }
    }

    fn effective_display_rotation(core: &CoreState) -> Rotation {
        if core.prefs.portrait_rotated_180 {
            Rotation::Deg180
        } else if matches!(core.surface_geom.rotation, Rotation::Deg180) {
            Rotation::Deg0
        } else {
            core.surface_geom.rotation
        }
    }

    fn build_unified_reader(book_id: &str, title: &str, core: &CoreState) -> ReaderController {
        let mut ctrl = ReaderController::new(
            book_id,
            title,
            ControlProfile::Comic(Self::comic_control_from_prefs(core)),
            Instant::now(),
        );
        let dl_label = i18n::text("eink_reader_tab_download");
        ctrl.panel.app_config = ReaderAppConfig {
            search: false,
            script: false,
            source_label: None,
            tabs: vec![ReaderAppTab {
                id: "download".to_owned(),
                label: dl_label.clone(),
                icon: IconId::Download,
                rows: vec![PanelRow::Actions {
                    label: dl_label,
                    buttons: vec![
                        PanelActionButton::new(
                            i18n::text("eink_reader_dl_current"),
                            "download",
                        ),
                        PanelActionButton::new(
                            i18n::text("eink_reader_dl_next_10"),
                            "download_next_10",
                        ),
                    ],
                }],
            }],
        };
        ctrl.set_tap_zone_preset(core.prefs.tap_zone_preset);
        ctrl.panel.display.dark_mode = core.prefs.dark_mode;
        ctrl.panel.display.frontlight_brightness = core.frontlight.brightness();
        ctrl.panel.display.frontlight_warmth = core.frontlight.warmth();
        ctrl.panel.display.supports_frontlight = core.frontlight.capabilities().brightness;
        ctrl.panel.display.supports_warmth = core.frontlight.capabilities().warmth;
        ctrl.panel.display.refresh_preset = core.prefs.refresh_preset;
        ctrl.panel.display.full_refresh_every = core.prefs.full_refresh_every;
        ctrl.panel.display.rotation = Self::effective_display_rotation(core);
        ctrl
    }

    fn current_comic_image_options(&self) -> ComicImageOptions {
        ComicImageOptions {
            smart_crop: self.core.prefs.smart_crop,
            contrast: self.core.prefs.contrast,
            gamma: self.core.prefs.gamma,
            sharpen: self.core.prefs.sharpen,
        }
    }

    fn sync_unified_reader_from_session(&mut self) {
        let Some(session) = self.reader.as_ref() else {
            return;
        };
        let ep_count = self
            .core
            .detail_for(&session.comic_id)
            .map_or(1, |d| d.episodes.len().max(1));
        self.unified_reader.set_chapter_info(
            session.episode_index,
            ep_count,
            &session.episode_title,
            session.page_index,
            session.total_pages,
        );
        self.reader_ctrl
            .set_tap_zone_preset(self.core.prefs.tap_zone_preset);
        self.unified_reader
            .set_tap_zone_preset(self.core.prefs.tap_zone_preset);
        self.unified_reader.panel.profile =
            ControlProfile::Comic(Self::comic_control_from_prefs(&self.core));
        if let ControlProfile::Comic(comic) = &mut self.unified_reader.panel.profile {
            comic.set_zoom(self.reader_ctrl.zoom_pan.zoom);
        }
        self.unified_reader.panel.display.dark_mode = self.core.prefs.dark_mode;
        self.unified_reader.panel.display.frontlight_brightness = self.core.frontlight.brightness();
        self.unified_reader.panel.display.frontlight_warmth = self.core.frontlight.warmth();
        self.unified_reader.panel.display.supports_frontlight =
            self.core.frontlight.capabilities().brightness;
        self.unified_reader.panel.display.supports_warmth =
            self.core.frontlight.capabilities().warmth;
        self.unified_reader.panel.display.refresh_preset = self.core.prefs.refresh_preset;
        self.unified_reader.panel.display.full_refresh_every = self.core.prefs.full_refresh_every;
        self.unified_reader.panel.display.rotation = Self::effective_display_rotation(&self.core);
    }

    /// Table of contents items for the unified `kindle_reader_kit` left drawer.
    pub fn current_reader_toc(&self) -> Vec<TocItem> {
        let Some(session) = self.reader.as_ref() else {
            return Vec::new();
        };
        let Some(detail) = self.core.detail_for(&session.comic_id) else {
            return Vec::new();
        };
        detail
            .episodes
            .iter()
            .enumerate()
            .map(|(idx, ep)| {
                let title = if ep.title.is_empty() {
                    i18n::format("common_chapter", &[("episode", ep.short_title.clone())])
                } else {
                    ep.title.clone()
                };
                let is_locked = ep.access == EpisodeAccess::Locked;
                let meta = if is_locked {
                    if let Some(gold) = ep.pay_gold {
                        i18n::format("eink_reader_gold_price", &[("gold", format!("{gold:.0}"))])
                    } else {
                        i18n::text("eink_reader_locked")
                    }
                } else if self.core.is_episode_downloaded(&session.comic_id, &ep.id) {
                    i18n::shell_strings().detail.status_cached.clone()
                } else if idx == session.episode_index {
                    i18n::text("eink_detail_ep_current")
                } else if ep.read {
                    i18n::text("eink_detail_ep_read")
                } else {
                    String::new()
                };
                let mut item = TocItem::new(idx, title);
                item.is_read = ep.read;
                item.is_locked = is_locked;
                if !meta.is_empty() {
                    item.meta = Some(meta);
                }
                item
            })
            .collect()
    }

    /// Build the active [`PageScene::FullBleedRaster`] for unified reader rendering.
    pub fn current_page_scene(&self) -> PageScene {
        if let Some(scene) = &self.current_scene {
            return scene.clone();
        }
        if self.pending_reader_page.is_some() {
            let paper = if self.core.prefs.dark_mode {
                0x00u8
            } else {
                0xFFu8
            };
            let blank = GrayImageRef::from_vec(vec![paper], 1, 1, 0, SurfaceClass::Binary);
            return PageScene::FullBleedRaster(blank);
        }
        let img = self.current_page_image.clone().unwrap_or_else(|| {
            let geom = self.core.surface_geom;
            let seed = self.reader.as_ref().map_or(0, |r| r.page_index);
            synthetic_manga_page(
                geom.fb_width,
                geom.fb_height,
                geom.rotation,
                geom.inverted_gray8,
                seed,
                self.core.prefs.dither,
            )
        });
        PageScene::FullBleedRaster(img)
    }

    /// Render the active comic reader directly through the shared
    /// [`kindle_reader_kit::render_reader_view`] component.
    pub fn render_unified_reader_view(&self, ui: &mut Ui<'_, ReaderAction>) -> NodeId {
        let scene = self.current_page_scene();
        let toc = self.current_reader_toc();
        let author = self
            .reader
            .as_ref()
            .and_then(|r| self.core.detail_for(&r.comic_id))
            .map(|d| d.comic.author)
            .filter(|a| !a.is_empty());
        let extras = ReaderRenderExtras {
            status: &self.status_snapshot,
            author: author.as_deref(),
            discovered_fonts: &[],
            toast_msg: self.toast_message.as_deref(),
            content_status: ReaderContentStatus::Ready,
            search_highlight: None,
        };
        render_reader_view(
            ui,
            &self.unified_reader,
            &scene,
            &toc,
            &extras,
            i18n::reader_strings(),
        )
    }

    /// Attach the live `EventLoopCore` `AppProxy` so the background Tokio actor
    /// can push online QR, catalog, decrypted page, and download updates directly
    /// into the UI event loop via `WakePipe`, and switch cold page turns onto the
    /// non-blocking interactive loading path.
    pub fn attach_proxy(&mut self, proxy: AppProxy<BiliAction>) {
        self.async_page_loading = true;
        self.backend.attach_proxy(proxy);
        if self.backend.is_online_capable() {
            let _ = self.backend.send(BackendCommand::SyncShelf);
        }
    }

    /// Explicitly toggle non-blocking interactive page loading (enabled
    /// automatically when an event-loop proxy is attached via [`Self::attach_proxy`]).
    pub fn set_async_page_loading(&mut self, enabled: bool) {
        self.async_page_loading = enabled;
    }

    fn apply_initial_screen(&mut self, target: Screen) {
        match target {
            Screen::Shelf => self.screen = Screen::Shelf,
            Screen::Explore => self.screen = Screen::Explore,
            Screen::Rank => self.screen = Screen::Rank,
            Screen::Search => {
                self.screen = Screen::Search;
                self.ensure_search_placeholder();
                let title = i18n::text("eink_search_title");
                self.search_input
                    .open_ime(&mut self.ime, SearchFieldTarget::Catalog, &title, false);
            }
            Screen::Detail => {
                if self.selected_comic_id.is_some() {
                    self.screen = Screen::Detail;
                }
            }
            Screen::Reader => {
                if let Some(id) = self.selected_comic_id.clone() {
                    self.open_reader_session(&id, None);
                }
            }
            Screen::Downloads => self.screen = Screen::Downloads,
            Screen::QrLogin => {
                self.ensure_qr_ready();
                self.screen = Screen::QrLogin;
            }
            Screen::Settings => {
                self.screen = Screen::Settings;
            }
            Screen::Sleep => self.screen = Screen::Sleep,
        }
    }

    fn ensure_search_placeholder(&mut self) {
        if self.search_input.placeholder().is_empty() {
            let text = self.search_input.text().to_owned();
            let mut next = TextInputState::new(i18n::text_ref("eink_search_placeholder"))
                .with_policy(AdmissionPolicy::search_query(64, 32));
            if !text.is_empty() {
                let _ = next.insert_str(&text);
            }
            self.search_input = next;
        }
    }

    fn show_toast(&mut self, message: impl Into<String>, ctx: &mut AppContext<BiliAction>) {
        self.toast_message = Some(message.into());
        ctx.schedule_timer(
            TOAST_TIMER_ID,
            Duration::from_secs(3),
            BiliAction::DismissToast,
        );
    }

    fn ensure_qr_ready(&mut self) {
        if self.backend.is_online_capable() {
            if self.core.qr_key.is_none() && !self.core.signed_in {
                self.core.qr_status = i18n::text("eink_qr_loading_status");
                let _ = self.backend.send(BackendCommand::StartQrLogin);
            }
            return;
        }
        if self.core.qr_payload.is_empty() {
            self.core.qr_payload =
                "https://manga.bilibili.com/login?client=bilicomics-eink&v=1".to_owned();
        }
        if self.qr_image.is_none() {
            self.qr_image =
                render_qr_image(&self.core.qr_payload, 5, 2, next_image_generation()).ok();
        }
    }

    /// Synchronize active physical surface geometry (rotation / Y8INV polarity)
    /// so pre-encoded manga pages always take the zero-copy scanout fast path.
    pub fn sync_surface_geometry(&mut self, geom: SurfaceGeometry) {
        if self.core.surface_geom != geom {
            self.core.surface_geom = geom;
            let (log_w, log_h) = geom.logical_size();
            self.reader_ctrl.vertical = VerticalStripState::new(
                log_w,
                log_h,
                self.reader_ctrl.vertical.total_scaled_height,
            );
            let current = self.reader.as_ref().map(|r| (r.page_index, r.total_pages));
            let opts = self.current_comic_image_options();
            self.pipeline.reconfigure_with_options(
                geom,
                self.core.prefs.fit,
                self.core.prefs.dither,
                self.core.prefs.dark_mode,
                opts,
                current,
            );
            self.core.prefs.portrait_rotated_180 = matches!(geom.rotation, Rotation::Deg180);
            self.unified_reader.panel.display.rotation = geom.rotation;
            self.refresh_current_reader_page();
        }
    }

    /// Load only already-cached `.g8` thumbnails via `CoverThumbStore` without PNG decoding.
    pub fn prewarm_cached_shelf_covers(&mut self) {
        let count = if self.core.config.device.is_scribe() {
            15
        } else {
            6
        };
        let ids: Vec<String> = self
            .core
            .comics
            .iter()
            .take(count)
            .map(|c| c.id.clone())
            .collect();
        for id in ids {
            let _ = self.pipeline.load_cached_cover_only(&id);
        }
    }

    fn shelf_per_page(&self) -> usize {
        if self.core.config.device.is_scribe() {
            15
        } else {
            6
        }
    }

    fn is_comic_visible_on_current_shelf_page(&self, comic_id: &str) -> bool {
        let per_page = self.shelf_per_page();
        let filtered = self
            .core
            .filtered_shelf_comics(self.shelf_filter, self.shelf_sort);
        let total_pages = filtered.len().div_ceil(per_page).max(1);
        let cur_page = self.shelf_page.clamp(1, total_pages);
        let start = (cur_page - 1) * per_page;
        let end = (start + per_page).min(filtered.len());
        filtered[start..end].iter().any(|c| c.id == comic_id)
    }

    pub fn prewarm_shelf_covers(&mut self) -> usize {
        self.covers_warmed = true;
        let before = self.pipeline.cached_cover_count();
        let per_page = self.shelf_per_page();
        let filtered = self
            .core
            .filtered_shelf_comics(self.shelf_filter, self.shelf_sort);
        let total_pages = filtered.len().div_ceil(per_page).max(1);
        let cur_page = self.shelf_page.clamp(1, total_pages);

        // Warm current page first, then adjacent pages (`cur_page + 1`, `cur_page - 1`)
        // so continuous left/right shelf paging hits RAM with zero decode lag.
        let mut pages_to_warm = Vec::with_capacity(3);
        pages_to_warm.push(cur_page);
        if cur_page < total_pages {
            pages_to_warm.push(cur_page + 1);
        }
        if cur_page > 1 {
            pages_to_warm.push(cur_page - 1);
        }
        let mut ids = Vec::with_capacity(per_page * pages_to_warm.len());
        for p in pages_to_warm {
            let start = (p - 1) * per_page;
            let end = (start + per_page).min(filtered.len());
            for c in &filtered[start..end] {
                ids.push(c.id.clone());
            }
        }
        for id in ids {
            if let Some(path) = self.core.cover_paths.get(&id).cloned() {
                let _ = self.pipeline.load_or_get_cover(&id, &path);
            }
        }
        self.pipeline.cached_cover_count().saturating_sub(before)
    }

    fn cover_for(&self, comic_id: &str) -> Option<GrayImageRef> {
        if !self.covers_warmed {
            return None;
        }
        self.pipeline.get_cover(comic_id)
    }

    fn ensure_cover_loaded(&mut self, comic_id: &str) {
        self.covers_warmed = true;
        if self.pipeline.get_cover(comic_id).is_some() {
            return;
        }
        if let Some(path) = self.core.cover_paths.get(comic_id).cloned() {
            let _ = self.pipeline.load_or_get_cover(comic_id, &path);
        }
    }

    pub fn open_reader_session(&mut self, comic_id: &str, episode_index: Option<usize>) {
        self.core.finish_deferred_startup();
        let needs_real_detail =
            self.backend.is_online_capable() && !self.core.has_persisted_detail(comic_id);
        if let Some(session) = self.core.build_reader_session(comic_id, episode_index) {
            self.selected_comic_id = Some(comic_id.to_owned());
            let (cw, ch) = self.core.surface_geom.canvas_size();
            let dims = session.resolved_page_dims((cw, ch));
            let spread_opts = SpreadOptions {
                cover_alone: true,
                rtl: self.core.prefs.direction == PageDirection::RightToLeft,
                wide_aspect_threshold: 1.15,
            };
            self.reader_ctrl.set_mode(self.core.prefs.reading_mode);
            self.reader_ctrl
                .set_tap_zone_preset(self.core.prefs.tap_zone_preset);
            self.reader_ctrl.set_spread_options(spread_opts, &dims);
            self.reader_ctrl.set_page_index(session.page_index);

            let online_streaming = self.backend.is_online_capable()
                && session.page_paths.iter().any(Option::is_none);
            self.pipeline.set_episode_with_mode(
                &session.episode_id,
                session.page_paths.clone(),
                session.total_pages,
                session.page_index,
                !online_streaming,
            );

            if needs_real_detail {
                // Local detail/episode list is missing (e.g. opened reader directly
                // before visiting comic detail). Fetch real episodes first instead of
                // requesting pages with the synthetic `{comic_id}-ep1` placeholder.
                let _ = self.backend.send(BackendCommand::LoadDetail {
                    comic_id: comic_id.to_owned(),
                });
            } else {
                // If online and this episode has uncached pages, kick off batched decryption/fetch.
                if self.backend.is_online_capable()
                    && session
                        .page_paths
                        .get(session.page_index)
                        .is_none_or(Option::is_none)
                {
                    let _ = self.backend.send(BackendCommand::FetchEpisodePages {
                        comic_id: session.comic_id.clone(),
                        episode_id: session.episode_id.clone(),
                        start_page: session.page_index,
                    });
                }

                if self.backend.is_online_capable() && self.core.signed_in {
                    let _ = self.backend.send(BackendCommand::RecordHistory {
                        comic_id: session.comic_id.clone(),
                        episode_id: session.episode_id.clone(),
                    });
                }
            }

            self.unified_reader =
                Self::build_unified_reader(&session.comic_id, &session.comic_title, &self.core);
            self.reader = Some(session);
            self.sync_unified_reader_from_session();
            self.screen = Screen::Reader;
            self.reader_chrome_visible = false;
            self.reader_overlay = ReaderOverlay::None;
            self.unified_reader.set_chrome_visible(false);
            self.refresh_current_reader_page();
        }
    }

    #[inline]
    fn page_wait_budget(&self) -> Duration {
        if self.async_page_loading {
            INTERACTIVE_PAGE_WAIT
        } else {
            SYNC_PAGE_WAIT
        }
    }

    fn clear_pending_reader_page(&mut self) {
        self.pending_reader_page = None;
        self.pending_poll_attempts = 0;
    }

    fn mark_current_page_pending(&mut self, episode_id: String, page_index: usize) {
        let same_target = self
            .pending_reader_page
            .as_ref()
            .is_some_and(|(ep, idx)| ep == &episode_id && *idx == page_index);
        if !same_target {
            self.pending_poll_attempts = 0;
        }
        self.pending_reader_page = Some((episode_id, page_index));
        self.current_page_image = None;
        self.current_scene = None;
        self.current_prepared = None;
        self.sync_unified_reader_from_session();
    }

    fn pending_page_has_active_decode(&self, page_idx: usize) -> bool {
        if self.reader_ctrl.mode() == ReadingMode::DoubleSpread
            && let Some(kindle_comic_kit::SpreadPair::Pair { left, right, .. }) =
                self.reader_ctrl.current_spread()
        {
            return self.pipeline.has_page_source(left) && self.pipeline.has_page_source(right);
        }
        self.pipeline.has_page_source(page_idx)
    }

    fn sync_page_load_timer(&self, ctx: &mut AppContext<BiliAction>) {
        if self.screen == Screen::Reader
            && let Some((_, page_idx)) = self.pending_reader_page.as_ref()
            && self.pending_page_has_active_decode(*page_idx)
            && self.pending_poll_attempts < MAX_PENDING_PAGE_POLLS
        {
            ctx.schedule_timer(
                PAGE_LOAD_POLL_TIMER_ID,
                PAGE_LOAD_POLL_INTERVAL,
                BiliAction::PollPendingPage,
            );
        } else {
            ctx.cancel_timer(PAGE_LOAD_POLL_TIMER_ID);
        }
    }

    fn set_current_raster_page(
        &mut self,
        img: GrayImageRef,
        prepared: Option<Arc<PreparedComicPage>>,
    ) {
        self.current_scene = Some(PageScene::FullBleedRaster(img.clone()));
        self.current_page_image = Some(img);
        self.current_prepared = prepared;
    }

    fn refresh_current_reader_page(&mut self) {
        let wait = self.page_wait_budget();
        self.refresh_current_reader_page_with_wait(wait);
    }

    fn refresh_current_reader_page_with_wait(&mut self, wait_budget: Duration) {
        let Some((episode_id, page_idx, total)) = self
            .reader
            .as_ref()
            .map(|s| (s.episode_id.clone(), s.page_index, s.total_pages))
        else {
            return;
        };

        let rtl = self.core.prefs.direction == PageDirection::RightToLeft;
        let (outcome, was_warm) = self.pipeline.compose_viewport(
            &mut self.reader_ctrl,
            page_idx,
            total,
            rtl,
            self.core.prefs.split_wide,
            wait_budget,
        );
        match outcome {
            ComicViewportOutcome::Ready(frame) => {
                self.last_turn_was_warm = was_warm;
                self.clear_pending_reader_page();
                self.set_current_raster_page(frame.image, frame.prepared);
                self.sync_unified_reader_from_session();
            }
            ComicViewportOutcome::Pending => {
                self.last_turn_was_warm = false;
                self.mark_current_page_pending(episode_id, page_idx);
            }
        }
    }

    fn sync_overlay_from_unified_reader(&mut self) {
        self.reader_chrome_visible = self.unified_reader.is_any_menu_open();
        self.reader_overlay = if self.unified_reader.panel.drawer.is_open() {
            ReaderOverlay::Episodes
        } else {
            match self.unified_reader.panel.active_tab {
                ReaderPanelTab::None => ReaderOverlay::None,
                ReaderPanelTab::Display => ReaderOverlay::Frontlight,
                ReaderPanelTab::ModeSettings | ReaderPanelTab::App(_) => ReaderOverlay::Settings,
            }
        };
    }

    fn apply_comic_action(&mut self, action: ComicAction, ctx: &mut AppContext<BiliAction>) {
        match action {
            ComicAction::None => {}
            ComicAction::ToggleMenu => {
                let next = !self.unified_reader.is_any_menu_open();
                if next {
                    self.refresh_status_snapshot();
                }
                self.unified_reader.set_chrome_visible(next);
                self.sync_overlay_from_unified_reader();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            ComicAction::PageChanged { page_index, intent } => {
                if let Some(session) = self.reader.as_mut() {
                    session.page_index = page_index;
                    if self.backend.is_online_capable()
                        && session
                            .page_paths
                            .get(page_index)
                            .is_none_or(Option::is_none)
                    {
                        let _ = self.backend.send(BackendCommand::FetchEpisodePages {
                            comic_id: session.comic_id.clone(),
                            episode_id: session.episode_id.clone(),
                            start_page: page_index,
                        });
                    }
                }
                self.toast_message = None;
                self.refresh_current_reader_page();
                self.sync_page_load_timer(ctx);
                self.anchor_dirty = true;
                let effective_intent = if self.pending_reader_page.is_some() {
                    RefreshIntent::FastUi
                } else {
                    intent
                };
                ctx.request_refresh(effective_intent);
            }
            ComicAction::SpreadChanged { spread, intent, .. } => {
                let primary = spread.primary_page();
                if let Some(session) = self.reader.as_mut() {
                    session.page_index = primary;
                }
                self.toast_message = None;
                self.refresh_current_reader_page();
                self.sync_page_load_timer(ctx);
                self.anchor_dirty = true;
                let effective_intent = if self.pending_reader_page.is_some() {
                    RefreshIntent::FastUi
                } else {
                    intent
                };
                ctx.request_refresh(effective_intent);
            }
            ComicAction::VerticalScrolled {
                page_index, intent, ..
            } => {
                if let Some(session) = self.reader.as_mut() {
                    session.page_index = page_index;
                }
                self.refresh_current_reader_page();
                self.sync_page_load_timer(ctx);
                self.anchor_dirty = true;
                let effective_intent = if self.pending_reader_page.is_some() {
                    RefreshIntent::FastUi
                } else {
                    intent
                };
                ctx.request_refresh(effective_intent);
            }
            ComicAction::PanelChanged { intent, .. } => {
                self.refresh_current_reader_page();
                ctx.request_refresh(intent);
            }
            ComicAction::Panned { intent } => {
                self.refresh_current_reader_page();
                self.sync_page_load_timer(ctx);
                ctx.request_refresh(intent);
            }
            ComicAction::NeedNextChapter => {
                let next_ep = self.reader.as_ref().and_then(|r| {
                    let detail = self.core.detail_for(&r.comic_id)?;
                    (r.episode_index + 1 < detail.episodes.len())
                        .then(|| (r.comic_id.clone(), r.episode_index + 1))
                });
                if let Some((cid, idx)) = next_ep {
                    self.flush_reading_progress();
                    self.open_reader_session(&cid, Some(idx));
                    self.sync_page_load_timer(ctx);
                    let intent = if self.pending_reader_page.is_some() {
                        RefreshIntent::FastUi
                    } else {
                        RefreshIntent::PageTurn { swipe: None }
                    };
                    ctx.request_refresh(intent);
                } else {
                    self.show_toast(i18n::text("eink_reader_end_of_ep"), ctx);
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            ComicAction::NeedPreviousChapter => {
                let prev_ep = self.reader.as_ref().and_then(|r| {
                    (r.episode_index > 0).then(|| (r.comic_id.clone(), r.episode_index - 1))
                });
                if let Some((cid, idx)) = prev_ep {
                    self.flush_reading_progress();
                    self.open_reader_session(&cid, Some(idx));
                    self.sync_page_load_timer(ctx);
                    let intent = if self.pending_reader_page.is_some() {
                        RefreshIntent::FastUi
                    } else {
                        RefreshIntent::PageTurn { swipe: None }
                    };
                    ctx.request_refresh(intent);
                } else {
                    self.show_toast(i18n::text("eink_reader_first_page"), ctx);
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
        }
    }

    fn apply_reader_action(&mut self, action: ReaderAction, ctx: &mut AppContext<BiliAction>) {
        if matches!(
            action,
            ReaderAction::ToggleChrome
                | ReaderAction::OpenDrawer(_)
                | ReaderAction::SelectTab(_)
        ) {
            self.refresh_status_snapshot();
        }
        let is_rotate_action = matches!(
            action,
            ReaderAction::ToggleRotate180 | ReaderAction::SetRotation(_)
        );
        let scene_snapshot = self.current_scene.clone();
        let res = self
            .unified_reader
            .apply_action(action, scene_snapshot.as_ref(), Instant::now());

        if is_rotate_action {
            self.core.prefs.portrait_rotated_180 =
                self.unified_reader.panel.display.is_rotated_180();
            self.core.save_preferences();
        }

        self.sync_overlay_from_unified_reader();

        // Sync display settings delta back to CoreState + AppContext.
        let delta = res.display_delta;
        if let Some(dark) = delta.dark_mode {
            self.core.prefs.dark_mode = dark;
            let current = self.reader.as_ref().map(|r| (r.page_index, r.total_pages));
            let opts = self.current_comic_image_options();
            self.pipeline.reconfigure_with_options(
                self.core.surface_geom,
                self.core.prefs.fit,
                self.core.prefs.dither,
                dark,
                opts,
                current,
            );
        }
        if delta.any_frontlight() {
            if let Some(b) = delta.frontlight_brightness {
                self.core.prefs.brightness = self.core.frontlight.set_brightness(b);
            }
            if let Some(w) = delta.frontlight_warmth {
                self.core.prefs.warmth = self.core.frontlight.set_warmth(w);
            }
        }
        if let Some(preset) = delta.refresh_preset {
            self.core.prefs.refresh_preset = preset;
        }
        if let Some(every) = delta.full_refresh_every {
            self.core.prefs.full_refresh_every = every;
        }
        if !delta.is_empty() {
            let prefs = &self.core.prefs;
            delta.apply_to_context(ctx, || prefs.to_refresh_policy());
            self.core.save_preferences();
            if delta.dark_mode.is_some() {
                self.refresh_current_reader_page();
            }
        }

        // Sync ControlProfile::Comic mutations back to CoreState, ComicReaderController, and Pipeline.
        if res.layout_invalidated
            && let ControlProfile::Comic(comic) = self.unified_reader.panel.profile.clone()
        {
            let new_mode = comic.to_comic_reading_mode();
            self.core.prefs.reading_mode = new_mode;
            self.core.prefs.direction = match comic.direction {
                ComicDirection::Ltr => PageDirection::LeftToRight,
                ComicDirection::Rtl => PageDirection::RightToLeft,
            };
            self.core.prefs.fit = Self::comic_fit_to_fit_mode(comic.fit_mode);
            self.core.prefs.smart_crop = comic.smart_crop;
            self.core.prefs.split_wide = comic.split_wide;
            self.core.prefs.contrast = comic.contrast;
            self.core.prefs.gamma = comic.gamma;
            self.core.prefs.sharpen = comic.sharpen;
            self.core.prefs.dither = SpatialDither::from_imaging(comic.dither);
            self.reader_ctrl.set_mode(new_mode);
            if let Some(session) = self.reader.as_ref() {
                let (cw, ch) = self.core.surface_geom.canvas_size();
                let dims = session.resolved_page_dims((cw, ch));
                self.reader_ctrl.set_spread_options(
                    SpreadOptions {
                        cover_alone: true,
                        rtl: self.core.prefs.direction == PageDirection::RightToLeft,
                        wide_aspect_threshold: 1.15,
                    },
                    &dims,
                );
                self.reader_ctrl.set_page_index(session.page_index);
            }
            let current = self.reader.as_ref().map(|r| (r.page_index, r.total_pages));
            let opts = self.current_comic_image_options();
            self.pipeline.reconfigure_with_options(
                self.core.surface_geom,
                self.core.prefs.fit,
                self.core.prefs.dither,
                self.core.prefs.dark_mode,
                opts,
                current,
            );
            self.core.save_preferences();
            self.refresh_current_reader_page();
        }

        if res.comic_zoom_reset {
            self.reader_ctrl.zoom_pan.reset();
            self.refresh_current_reader_page();
        }

        // Handle page changes initiated by ReaderController (PrevPage, NextPage, ScrubComicPage, ReturnFromComicJump).
        if res.page_changed
            && let Some(session) = self.reader.as_mut()
        {
            let new_idx = self.unified_reader.page_index();
            session.page_index = new_idx;
            self.reader_ctrl.set_page_index(new_idx);
            if self.backend.is_online_capable()
                && session.page_paths.get(new_idx).is_none_or(Option::is_none)
            {
                let _ = self.backend.send(BackendCommand::FetchEpisodePages {
                    comic_id: session.comic_id.clone(),
                    episode_id: session.episode_id.clone(),
                    start_page: new_idx,
                });
            }
            self.anchor_dirty = true;
            self.refresh_current_reader_page();
        }

        // Handle navigation requests (exit, chapter load, bookmark jump).
        if let Some(nav) = res.navigation {
            match nav {
                NavigationRequest::ExitReader => {
                    self.flush_reading_progress();
                    self.clear_pending_reader_page();
                    let target = self.nav_back_stack.pop().unwrap_or(Screen::Shelf);
                    self.refresh_status_snapshot();
                    self.screen = target;
                }
                NavigationRequest::LoadChapter {
                    chapter_index,
                    start_at_end,
                } => {
                    if let Some(comic_id) = self.reader.as_ref().map(|r| r.comic_id.clone()) {
                        self.flush_reading_progress();
                        self.open_reader_session(&comic_id, Some(chapter_index));
                        if start_at_end && let Some(session) = self.reader.as_mut() {
                            let last = session.total_pages.saturating_sub(1);
                            session.page_index = last;
                            self.reader_ctrl.set_page_index(last);
                            self.refresh_current_reader_page();
                        }
                    }
                }
                NavigationRequest::JumpToBookmark(bm) => {
                    if let Some(comic_id) = self.reader.as_ref().map(|r| r.comic_id.clone()) {
                        self.flush_reading_progress();
                        self.open_reader_session(&comic_id, Some(bm.chapter_index));
                        if let Some(session) = self.reader.as_mut() {
                            let target = bm.page_index.min(session.total_pages.saturating_sub(1));
                            session.page_index = target;
                            self.reader_ctrl.set_page_index(target);
                            self.refresh_current_reader_page();
                        }
                    }
                }
                NavigationRequest::ScrubToPercent(_) => {}
            }
        }

        if let Some(ext_id) = res.extension_triggered {
            self.handle_reader_extension(&ext_id, ctx);
        }

        if res.flush_due.is_some() {
            self.flush_reading_progress();
        }

        self.sync_page_load_timer(ctx);
        let effective_intent = if self.screen == Screen::Reader
            && self.pending_reader_page.is_some()
            && matches!(res.refresh_intent, RefreshIntent::PageTurn { .. })
        {
            RefreshIntent::FastUi
        } else if delta.any_frontlight() {
            // Sliders sit inside panels with 1px gray rules / anti-aliased labels;
            // use non-flashing GL16 (`UiNormal`) instead of binary DU (`FastUi`).
            RefreshIntent::UiNormal
        } else {
            res.refresh_intent
        };
        ctx.request_refresh(effective_intent);
    }

    fn handle_reader_extension(&mut self, ext_id: &str, ctx: &mut AppContext<BiliAction>) {
        let Some(session) = self.reader.clone() else {
            return;
        };
        match ext_id {
            "unlock" => {
                if self.backend.is_online_capable() && self.core.signed_in {
                    if let Some(quote) = self.core.pending_unlock_quote.clone()
                        && quote.comic_id == session.comic_id
                        && quote.episode_id == session.episode_id
                    {
                        self.core.pending_unlock_quote = None;
                        let _ = self.backend.send(BackendCommand::UnlockEpisode {
                            comic_id: session.comic_id,
                            episode_id: session.episode_id,
                            pay_amount: quote.pay_gold,
                        });
                        self.show_toast(i18n::text("eink_reader_unlock_submitting"), ctx);
                    } else {
                        let _ = self.backend.send(BackendCommand::FetchUnlockQuote {
                            comic_id: session.comic_id,
                            episode_id: session.episode_id,
                        });
                        self.show_toast(i18n::text("eink_reader_unlock_quoting"), ctx);
                    }
                } else {
                    self.show_toast(i18n::text("eink_reader_unlock_offline"), ctx);
                }
            }
            "download" => {
                if let Some(detail) = self.core.detail_for(&session.comic_id)
                    && let Some(ep) = detail.episodes.get(session.episode_index)
                {
                    let _ = self.core.queue_episode_download(&detail.comic, ep);
                    if self.backend.is_online_capable() && self.core.signed_in {
                        let _ = self.backend.send(BackendCommand::EnqueueDownload {
                            comic: detail.comic.clone(),
                            episode: ep.clone(),
                        });
                    }
                    let msg = i18n::format("eink_dl_queued_toast", &[("title", ep.title.clone())]);
                    self.show_toast(msg, ctx);
                }
            }
            "download_next_10" => {
                if let Some(detail) = self.core.detail_for(&session.comic_id) {
                    let start = session.episode_index.saturating_add(1);
                    let mut queued = 0usize;
                    for ep in detail.episodes.iter().skip(start).take(10) {
                        if !self.core.is_episode_downloaded(&detail.comic.id, &ep.id) {
                            let _ = self.core.queue_episode_download(&detail.comic, ep);
                            if self.backend.is_online_capable() && self.core.signed_in {
                                let _ = self.backend.send(BackendCommand::EnqueueDownload {
                                    comic: detail.comic.clone(),
                                    episode: ep.clone(),
                                });
                            }
                            queued += 1;
                        }
                    }
                    let msg = if queued > 0 {
                        i18n::format(
                            "eink_detail_batch_queued",
                            &[("count", queued.to_string())],
                        )
                    } else {
                        i18n::text("eink_reader_dl_all_cached")
                    };
                    self.show_toast(msg, ctx);
                }
            }
            _ => {}
        }
    }

    pub fn flush_reading_progress(&mut self) {
        if self.anchor_dirty {
            self.anchor_dirty = false;
            if let Some(session) = self.reader.as_ref().cloned() {
                self.core.save_reading_anchor(&session);
                if self.backend.is_online_capable() && self.core.signed_in {
                    let _ = self.backend.send(BackendCommand::RecordHistory {
                        comic_id: session.comic_id,
                        episode_id: session.episode_id,
                    });
                }
            }
            self.unified_reader.mark_progress_flushed();
        }
    }

    fn build_nav_tabs<'a>() -> [ShellNavTab<'a, BiliAction>; 4] {
        let s = i18n::shell_strings();
        [
            ShellNavTab {
                icon: IconId::Book,
                label: s.nav.shelf.as_str(),
                action: BiliAction::Navigate(Screen::Shelf),
            },
            ShellNavTab {
                icon: IconId::Grid,
                label: i18n::text_ref("eink_nav_recommend"),
                action: BiliAction::Navigate(Screen::Explore),
            },
            ShellNavTab {
                icon: IconId::List,
                label: i18n::text_ref("eink_nav_rank"),
                action: BiliAction::Navigate(Screen::Rank),
            },
            ShellNavTab {
                icon: IconId::Settings,
                label: s.nav.settings.as_str(),
                action: BiliAction::Navigate(Screen::Settings),
            },
        ]
    }

    fn current_sleep_cover(&self) -> (String, String, Option<GrayImageRef>) {
        if let Some(session) = self.reader.as_ref() {
            let cover = self
                .cover_for(&session.comic_id)
                .or_else(|| self.current_page_image.clone());
            return (
                session.comic_title.clone(),
                format!(
                    "BiliComics · {} · p.{}",
                    session.episode_title,
                    session.page_index + 1
                ),
                cover,
            );
        }
        if let Some(comic) = self.core.comics.first() {
            return (
                comic.title.clone(),
                format!("BiliComics · {}", i18n::text_ref("sleep_neutral")),
                self.cover_for(&comic.id),
            );
        }
        (
            i18n::text("app_name"),
            i18n::text("sleep_neutral"),
            None,
        )
    }

    /// 1. Bookshelf screen (`KS1-P1-Shelf` 5x3 / `KPW6-P1-Shelf` 3x2).
    /// Tap cover -> open reader directly; long-press cover -> open comic detail (D3=A).
    fn render_shelf(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let strings = i18n::shell_strings();
        let nav_tabs = Self::build_nav_tabs();
        let page_size = shelf_items_per_page(&t);

        let items = self
            .core
            .filtered_shelf_comics(self.shelf_filter, self.shelf_sort);
        let total_pages = items.len().div_ceil(page_size).max(1);
        let cur_page = self.shelf_page.clamp(1, total_pages);
        let start = (cur_page - 1) * page_size;
        let visible = &items[start..items.len().min(start + page_size)];

        let filters = [
            (
                i18n::text_ref("eink_filter_all"),
                BiliAction::SetShelfFilter(ShelfFilter::All),
            ),
            (
                i18n::text_ref("eink_filter_reading"),
                BiliAction::SetShelfFilter(ShelfFilter::Reading),
            ),
            (
                i18n::text_ref("eink_filter_saved"),
                BiliAction::SetShelfFilter(ShelfFilter::Downloaded),
            ),
            (
                i18n::text_ref("eink_filter_fav"),
                BiliAction::SetShelfFilter(ShelfFilter::Favorites),
            ),
        ];
        let active_filter = match self.shelf_filter {
            ShelfFilter::All => 0,
            ShelfFilter::Reading => 1,
            ShelfFilter::Downloaded => 2,
            ShelfFilter::Favorites => 3,
        };

        let done_lbl = i18n::text_ref("eink_badge_done");
        let saved_lbl = i18n::text_ref("eink_filter_saved");
        let subs_with_prog: Vec<String> = visible
            .iter()
            .map(|comic| {
                let p = progress_subtitle(comic);
                if comic.author.is_empty() {
                    p
                } else {
                    format!("{} · {p}", comic.author)
                }
            })
            .collect();

        let cards: Vec<ShelfCardItem<'_, BiliAction>> = visible
            .iter()
            .enumerate()
            .map(|(idx, comic)| {
                let badge = if comic.finished && comic.progress >= 100 {
                    Some(done_lbl)
                } else if self.core.is_comic_downloaded(&comic.id) {
                    Some(saved_lbl)
                } else {
                    None
                };
                let (on_tap, on_long_press) = if self.core.prefs.tap_cover_open_reader {
                    (
                        BiliAction::OpenReader {
                            comic_id: comic.id.clone(),
                            episode_index: None,
                        },
                        Some(BiliAction::OpenDetail(comic.id.clone())),
                    )
                } else {
                    (
                        BiliAction::OpenDetail(comic.id.clone()),
                        Some(BiliAction::OpenReader {
                            comic_id: comic.id.clone(),
                            episode_index: None,
                        }),
                    )
                };
                ShelfCardItem {
                    title: &comic.title,
                    subtitle_with_progress: Some(subs_with_prog[idx].as_str()),
                    subtitle_plain: (!comic.author.is_empty()).then_some(comic.author.as_str()),
                    badge,
                    cover: self.cover_for(&comic.id),
                    on_tap,
                    on_long_press,
                }
            })
            .collect();

        // Zero-allocation Frame #1: only materialize manage_actions & jump_entries when open.
        let manage_actions = if self.sort_popover_open {
            vec![
                PopoverItem::new(
                    i18n::text_ref("eink_shelf_manage_sync"),
                    BiliAction::SyncShelf,
                ),
                PopoverItem::new(
                    i18n::text_ref("eink_shelf_manage_downloads"),
                    BiliAction::Navigate(Screen::Downloads),
                ),
                PopoverItem::new(
                    i18n::text_ref("eink_shelf_manage_login"),
                    BiliAction::Navigate(Screen::QrLogin),
                ),
                PopoverItem::new(
                    i18n::text_ref("eink_shelf_manage_sleep"),
                    BiliAction::EnterSleepCover,
                ),
            ]
        } else {
            Vec::new()
        };

        let more_menu = self.sort_popover_open.then(|| ShelfMoreMenuModel {
            active_sort: self.shelf_sort,
            on_select_sort: BiliAction::SetShelfSort,
            show_progress: self.core.prefs.shelf_show_progress,
            on_toggle_progress: BiliAction::ToggleShelfShowProgress,
            show_badge: self.core.prefs.shelf_show_badge,
            on_toggle_badge: BiliAction::ToggleShelfShowBadge,
            manage_actions: &manage_actions,
            on_dismiss: BiliAction::ToggleSortPopover,
        });

        let jump_labels: Vec<String> = if self.shelf_jump_open {
            (1..=total_pages).map(|p| format!("{p}")).collect()
        } else {
            Vec::new()
        };
        let jump_entries: Vec<JumpPageEntry<'_, BiliAction>> = jump_labels
            .iter()
            .enumerate()
            .map(|(idx, lbl)| JumpPageEntry {
                page: idx + 1,
                range_label: lbl.as_str(),
                on_select: BiliAction::SetShelfPage(idx + 1),
            })
            .collect();
        let per_group = t.jump_list_rows_per_screen.max(1);
        let total_groups = total_pages.div_ceil(per_group).max(1);
        let jump_group = self.shelf_jump_group.clamp(1, total_groups);

        let model = ShelfPageModel {
            kind: AppKind::Comic,
            status: &self.status_snapshot,
            nav_tabs: &nav_tabs,
            on_open_search: BiliAction::Navigate(Screen::Search),
            on_toggle_more_menu: BiliAction::ToggleSortPopover,
            filters: &filters,
            active_filter,
            filter_overflow_open: self.shelf_filter_overflow_open,
            on_toggle_filter_overflow: Some(BiliAction::ToggleShelfFilterOverflow),
            cards: &cards,
            show_progress: self.core.prefs.shelf_show_progress,
            show_badge: self.core.prefs.shelf_show_badge,
            current_page: cur_page,
            total_pages,
            on_prev_page: (cur_page > 1).then_some(BiliAction::ShelfPage(-1)),
            on_next_page: (cur_page < total_pages).then_some(BiliAction::ShelfPage(1)),
            jump_open: self.shelf_jump_open,
            on_toggle_jump: (total_pages > 1).then_some(BiliAction::ToggleShelfJump),
            jump_entries: &jump_entries,
            jump_group_page: jump_group,
            on_jump_prev_group: (jump_group > 1)
                .then(|| BiliAction::SetShelfJumpGroup(jump_group - 1)),
            on_jump_next_group: (jump_group < total_groups)
                .then(|| BiliAction::SetShelfJumpGroup(jump_group + 1)),
            on_empty_cta: Some(BiliAction::Navigate(Screen::Explore)),
            more_menu,
            toast_msg: self.toast_message.as_deref(),
        };
        render_shelf_page(ui, &model, strings);
    }

    /// 2. Recommend screen (Bottom Nav tab 1: Recommend).
    fn render_explore(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let nav_tabs = Self::build_nav_tabs();
        let (cols, _) = shelf_grid_dims(&t);
        let page_size = shelf_items_per_page(&t);
        let items = self.core.explore_comics(self.explore_tab);
        let total_pages = items.len().div_ceil(page_size).max(1);
        let cur_page = self.explore_page.clamp(1, total_pages);
        let start = (cur_page - 1) * page_size;
        let visible = &items[start..items.len().min(start + page_size)];
        let tab_idx = match self.explore_tab {
            ExploreTab::All => 0,
            ExploreTab::Hot => 1,
            ExploreTab::Completed => 2,
            ExploreTab::New => 3,
        };

        let hdr = i18n::text_ref("eink_nav_recommend");
        let tabs = [
            (
                i18n::text_ref("eink_explore_all"),
                BiliAction::SetExploreTab(ExploreTab::All),
            ),
            (
                i18n::text_ref("eink_explore_hot"),
                BiliAction::SetExploreTab(ExploreTab::Hot),
            ),
            (
                i18n::text_ref("eink_explore_done"),
                BiliAction::SetExploreTab(ExploreTab::Completed),
            ),
            (
                i18n::text_ref("eink_explore_new"),
                BiliAction::SetExploreTab(ExploreTab::New),
            ),
        ];

        let mut explore_hdr = ShellHeader::simple(
            hdr,
            None,
            Some((IconId::Search, BiliAction::Navigate(Screen::Search))),
        );
        if !visible.is_empty() && total_pages > 1 {
            explore_hdr = explore_hdr.with_pager(HeaderPager {
                current_page: cur_page,
                total_pages,
                jump_open: false,
                on_prev: (cur_page > 1).then_some(BiliAction::ExplorePage(-1)),
                on_open_jump: None,
                on_next: (cur_page < total_pages).then_some(BiliAction::ExplorePage(1)),
            });
        }

        render_shell_frame(
            ui,
            Some(&self.status_snapshot),
            Some(explore_hdr),
            Some((&nav_tabs, 1)),
            self.toast_message.as_deref(),
            |ui| {
                ui.panel(
                    LayoutStyle::fill_width().with_padding(Edges::vh(0, t.margin)),
                    BoxStyle::solid(t.palette.paper),
                    |ui| {
                        tab_strip_styled(ui, &tabs, tab_idx, true, None);
                    },
                );
                ui.panel(
                    LayoutStyle::fill_width().with_height(Size::Fixed(t.rule_width)),
                    BoxStyle::solid(t.palette.weak_line),
                    |_| {},
                );

                ui.vstack(
                    LayoutStyle::fill().with_padding(Edges::vh(t.gap_sm, t.margin)),
                    |ui| {
                        if visible.is_empty() {
                            empty_state(
                                ui,
                                IconId::Search,
                                i18n::text_ref("eink_explore_empty_title"),
                                Some(i18n::text_ref("eink_explore_empty_hint")),
                                None::<(&str, BiliAction)>,
                            );
                        } else {
                            let badges: Vec<String> = visible
                                .iter()
                                .map(|c| {
                                    i18n::format(
                                        "eink_badge_ch",
                                        &[("count", c.chapter_count.to_string())],
                                    )
                                })
                                .collect();
                            let cards: Vec<ShelfCardItem<'_, BiliAction>> = visible
                                .iter()
                                .enumerate()
                                .map(|(idx, comic)| {
                                    let (on_tap, on_long_press) =
                                        if self.core.prefs.tap_cover_open_reader {
                                            (
                                                BiliAction::OpenReader {
                                                    comic_id: comic.id.clone(),
                                                    episode_index: None,
                                                },
                                                Some(BiliAction::OpenDetail(comic.id.clone())),
                                            )
                                        } else {
                                            (
                                                BiliAction::OpenDetail(comic.id.clone()),
                                                Some(BiliAction::OpenReader {
                                                    comic_id: comic.id.clone(),
                                                    episode_index: None,
                                                }),
                                            )
                                        };
                                    ShelfCardItem {
                                        title: &comic.title,
                                        subtitle_with_progress: (!comic.genre.is_empty())
                                            .then_some(comic.genre.as_str()),
                                        subtitle_plain: (!comic.author.is_empty())
                                            .then_some(comic.author.as_str()),
                                        badge: Some(badges[idx].as_str()),
                                        cover: self.cover_for(&comic.id),
                                        on_tap,
                                        on_long_press,
                                    }
                                })
                                .collect();
                            render_cover_grid(ui, cols, &cards, true, true);
                        }
                    },
                );
            },
        );
    }

    /// 3. Rank screen (Bottom Nav tab 2: Ranking chart using List Kit).
    fn render_rank(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let nav_tabs = Self::build_nav_tabs();
        let per_page = if t.scribe { 10 } else { 7 };
        let items = self.core.explore_comics(self.rank_tab);
        let total_pages = items.len().div_ceil(per_page).max(1);
        let cur_page = self.rank_page.clamp(1, total_pages);
        let start = (cur_page - 1) * per_page;
        let visible = &items[start..items.len().min(start + per_page)];

        let tab_idx = match self.rank_tab {
            ExploreTab::New => 1,
            ExploreTab::Completed => 2,
            ExploreTab::Hot | ExploreTab::All => 0,
        };
        let tabs = [
            (
                i18n::text_ref("eink_rank_hot"),
                BiliAction::SetRankTab(ExploreTab::Hot),
            ),
            (
                i18n::text_ref("eink_rank_new"),
                BiliAction::SetRankTab(ExploreTab::New),
            ),
            (
                i18n::text_ref("eink_rank_done"),
                BiliAction::SetRankTab(ExploreTab::Completed),
            ),
        ];

        let mut rank_hdr = ShellHeader::simple(
            i18n::text_ref("eink_rank_title"),
            None,
            Some((IconId::Search, BiliAction::Navigate(Screen::Search))),
        );
        if !visible.is_empty() && total_pages > 1 {
            rank_hdr = rank_hdr.with_pager(HeaderPager {
                current_page: cur_page,
                total_pages,
                jump_open: false,
                on_prev: (cur_page > 1).then_some(BiliAction::RankPage(-1)),
                on_open_jump: None,
                on_next: (cur_page < total_pages).then_some(BiliAction::RankPage(1)),
            });
        }

        render_shell_frame(
            ui,
            Some(&self.status_snapshot),
            Some(rank_hdr),
            Some((&nav_tabs, 2)),
            self.toast_message.as_deref(),
            |ui| {
                ui.panel(
                    LayoutStyle::fill_width().with_padding(Edges::vh(0, t.margin)),
                    BoxStyle::solid(t.palette.paper),
                    |ui| {
                        tab_strip_styled(ui, &tabs, tab_idx, true, None);
                    },
                );
                ui.panel(
                    LayoutStyle::fill_width().with_height(Size::Fixed(t.rule_width)),
                    BoxStyle::solid(t.palette.weak_line),
                    |_| {},
                );

                ui.vstack(
                    LayoutStyle::fill().with_padding(Edges::vh(t.gap_sm, t.margin)),
                    |ui| {
                        if visible.is_empty() {
                            empty_state(
                                ui,
                                IconId::List,
                                i18n::text_ref("eink_explore_empty_title"),
                                Some(i18n::text_ref("eink_explore_empty_hint")),
                                None::<(&str, BiliAction)>,
                            );
                        } else {
                            let rank_nums: Vec<String> = (start..start + visible.len())
                                .map(|i| format!("{}", i + 1))
                                .collect();
                            let subs: Vec<String> = visible
                                .iter()
                                .map(|c| {
                                    if c.genre.is_empty() {
                                        c.author.clone()
                                    } else if c.author.is_empty() {
                                        c.genre.clone()
                                    } else {
                                        format!("{} · {}", c.author, c.genre)
                                    }
                                })
                                .collect();
                            let trailings: Vec<String> = visible
                                .iter()
                                .map(|c| {
                                    i18n::format(
                                        "eink_badge_ch",
                                        &[("count", c.chapter_count.to_string())],
                                    )
                                })
                                .collect();

                            for (idx, comic) in visible.iter().enumerate() {
                                chapter_row(
                                    ui,
                                    &ChapterRowModel {
                                        index_label: rank_nums[idx].as_str(),
                                        title: &comic.title,
                                        progress_label: (!subs[idx].is_empty())
                                            .then_some(subs[idx].as_str()),
                                        is_current: false,
                                        is_read: false,
                                        has_bookmark: false,
                                        trailing: ChapterTrailing::Text(trailings[idx].as_str()),
                                        batch_selected: None,
                                        enabled: true,
                                        row_height: Some(t.detail_chapter_row_height),
                                        on_tap: Some(BiliAction::OpenDetail(comic.id.clone())),
                                    },
                                );
                            }
                        }
                    },
                );
            },
        );
    }

    /// 4. Search screen (`KS1-I1-Search` / `KPW6-I1-Search`).
    fn render_search(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let strings = i18n::shell_strings();
        let dict = bundled_dictionary_in(Some(&self.core.config.data_dir));
        let keyboard_open = self.ime.is_open();
        let per_page = search_results_per_page(&t, keyboard_open);
        let query_empty = self.search_input.text().trim().is_empty();
        let results = self.core.search_comics(self.search_input.text());
        let total_pages = results.len().div_ceil(per_page).max(1);
        let cur_page = self.search_page.clamp(1, total_pages);
        let start = (cur_page - 1) * per_page;
        let visible = &results[start..results.len().min(start + per_page)];

        let recent_tags: Vec<(&str, BiliAction)> = self
            .recent_queries
            .iter()
            .take(6)
            .map(|q| (q.as_str(), BiliAction::ApplyRecentQuery(q.clone())))
            .collect();
        let hot_tags: Vec<(&str, BiliAction)> = self
            .core
            .comics
            .iter()
            .take(6)
            .map(|c| (c.title.as_str(), BiliAction::ApplyRecentQuery(c.title.clone())))
            .collect();

        let chapter_metas: Vec<String> = visible
            .iter()
            .map(|c| i18n::format("eink_badge_ch", &[("count", c.chapter_count.to_string())]))
            .collect();
        let items: Vec<SearchResultItem<'_, BiliAction>> = visible
            .iter()
            .enumerate()
            .map(|(i, comic)| SearchResultItem {
                title: &comic.title,
                author: &comic.author,
                latest_chapter: (!comic.genre.is_empty()).then_some(comic.genre.as_str()),
                source_meta: Some(chapter_metas[i].as_str()),
                cover: self.cover_for(&comic.id),
                on_tap: BiliAction::OpenDetail(comic.id.clone()),
            })
            .collect();

        let jump_labels: Vec<String> = if self.search_jump_open {
            (1..=total_pages).map(|p| format!("{p}")).collect()
        } else {
            Vec::new()
        };
        let jump_entries: Vec<JumpPageEntry<'_, BiliAction>> = jump_labels
            .iter()
            .enumerate()
            .map(|(idx, lbl)| JumpPageEntry {
                page: idx + 1,
                range_label: lbl.as_str(),
                on_select: BiliAction::SetSearchPage(idx + 1),
            })
            .collect();
        let per_group = t.jump_list_rows_per_screen.max(1);
        let total_groups = total_pages.div_ceil(per_group).max(1);
        let jump_group = self.search_jump_group.clamp(1, total_groups);

        let body = if query_empty && keyboard_open {
            SearchBodyState::Idle {
                recent: &recent_tags,
                on_clear_recent: (!recent_tags.is_empty())
                    .then_some(BiliAction::ClearRecentQueries),
                hot: &hot_tags,
            }
        } else if results.is_empty() {
            SearchBodyState::Empty {
                query: self.search_input.text(),
            }
        } else {
            SearchBodyState::Results {
                summary: None,
                items: &items,
                current_page: cur_page,
                total_pages,
                on_prev_page: (cur_page > 1).then(|| BiliAction::SetSearchPage(cur_page - 1)),
                on_next_page: (cur_page < total_pages)
                    .then(|| BiliAction::SetSearchPage(cur_page + 1)),
                jump_open: self.search_jump_open,
                on_toggle_jump: (total_pages > 1).then_some(BiliAction::ToggleSearchJump),
                jump_entries: &jump_entries,
                jump_group_page: jump_group,
                on_jump_prev_group: (jump_group > 1)
                    .then(|| BiliAction::SetSearchJumpGroup(jump_group - 1)),
                on_jump_next_group: (jump_group < total_groups)
                    .then(|| BiliAction::SetSearchJumpGroup(jump_group + 1)),
            }
        };

        let comp = (keyboard_open && !self.ime.input.composition.is_empty())
            .then_some(self.ime.input.composition.as_str());
        let model = SearchPageModel {
            status: &self.status_snapshot,
            on_back: BiliAction::NavigateBack,
            input: &self.search_input,
            composition: comp,
            on_focus_input: BiliAction::FocusSearch,
            on_clear_input: BiliAction::ClearSearch,
            keyboard_open,
            body,
            toast_msg: self.toast_message.as_deref(),
        };
        let search_action_lbl = i18n::text_ref("suite.kb.action_search");
        render_search_page(ui, &model, strings, |ui| {
            touch_keyboard(
                ui,
                &self.ime,
                dict,
                &strings.ui.keyboard,
                search_action_lbl,
                BiliAction::ImeKey,
            );
        });
    }

    fn detail_episodes_per_page(scribe: bool) -> usize {
        if scribe { 48 } else { 24 }
    }

    fn filtered_detail_episodes<'a>(
        &self,
        detail: &'a crate::domain::ComicDetail,
    ) -> Vec<(usize, &'a crate::domain::Episode)> {
        let mut list: Vec<(usize, &'a crate::domain::Episode)> = detail
            .episodes
            .iter()
            .enumerate()
            .filter(|(_, ep)| match self.detail_filter {
                DetailFilter::All => true,
                DetailFilter::Unread => !ep.read,
                DetailFilter::Cached => self.core.is_episode_downloaded(&detail.comic.id, &ep.id),
                DetailFilter::Bookmarks => false,
            })
            .collect();
        if !self.detail_sort_asc {
            list.reverse();
        }
        list
    }

    /// 5. Comic Detail screen (`KS1-I4-ComicDetail` / `KPW6-I4-ComicDetail`).
    fn render_detail(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let strings = i18n::shell_strings();
        let Some(comic_id) = self.selected_comic_id.as_deref() else {
            self.render_shelf(ui);
            return;
        };
        let Some(detail) = self.core.detail_for(comic_id) else {
            self.render_shelf(ui);
            return;
        };
        let comic = &detail.comic;
        let per_page = Self::detail_episodes_per_page(t.scribe);
        let filtered = self.filtered_detail_episodes(&detail);
        let total_pages = filtered.len().div_ceil(per_page).max(1);
        let cur_page = self.detail_episode_page.clamp(1, total_pages);
        let start = (cur_page - 1) * per_page;
        let visible_eps = &filtered[start..filtered.len().min(start + per_page)];

        let read_label = if comic.progress > 0 {
            strings.detail.continue_reading.as_str()
        } else {
            strings.detail.start_reading.as_str()
        };
        let pos_pct = progress_subtitle(comic);
        let pos_label = comic
            .last_episode_id
            .as_deref()
            .and_then(|id| detail.episodes.iter().find(|e| e.id == id))
            .map(|e| {
                if e.title.is_empty() {
                    if let Ok(num) = e.short_title.trim().parse::<usize>() {
                        strings.ui.list.episode_num(num)
                    } else {
                        i18n::format("common_chapter", &[("episode", e.short_title.clone())])
                    }
                } else {
                    e.title.clone()
                }
            });

        let status_val = if comic.finished {
            i18n::text_ref("eink_detail_status_finished")
        } else {
            i18n::text_ref("eink_detail_status_ongoing")
        };
        let ch_val = i18n::format(
            "common_chapters",
            &[("count", comic.chapter_count.max(detail.episodes.len() as u32).to_string())],
        );
        let mut meta_rows: Vec<(&str, &str)> = Vec::with_capacity(3);
        meta_rows.push((i18n::text_ref("eink_detail_meta_status"), status_val));
        if !comic.genre.is_empty() {
            meta_rows.push((i18n::text_ref("eink_detail_meta_genre"), comic.genre.as_str()));
        }
        meta_rows.push((i18n::text_ref("eink_detail_meta_chapters"), ch_val.as_str()));

        let is_bookmarks = self.detail_filter == DetailFilter::Bookmarks;
        let filters = [
            (
                strings.detail.filter_all.as_str(),
                BiliAction::SetDetailFilter(DetailFilter::All),
            ),
            (
                strings.detail.filter_unread.as_str(),
                BiliAction::SetDetailFilter(DetailFilter::Unread),
            ),
            (
                strings.detail.filter_downloaded.as_str(),
                BiliAction::SetDetailFilter(DetailFilter::Cached),
            ),
            (
                strings.detail.filter_bookmarks.as_str(),
                BiliAction::SetDetailFilter(DetailFilter::Bookmarks),
            ),
        ];
        let active_filter = match self.detail_filter {
            DetailFilter::All => 0,
            DetailFilter::Unread => 1,
            DetailFilter::Cached => 2,
            DetailFilter::Bookmarks => 3,
        };

        let ep_labels: Vec<String> = visible_eps
            .iter()
            .map(|(_, ep)| {
                let raw = if !ep.short_title.is_empty() {
                    if let Ok(num) = ep.short_title.trim().parse::<usize>() {
                        strings.ui.list.episode_num(num)
                    } else {
                        i18n::format("common_chapter", &[("episode", ep.short_title.clone())])
                    }
                } else {
                    ep.title.clone()
                };
                if ep.access == EpisodeAccess::Locked
                    && let Some(gold) = ep.pay_gold
                {
                    format!("{raw} ({gold:.0})")
                } else {
                    raw
                }
            })
            .collect();

        let ep_cells: Vec<EpisodeCellModel<'_, BiliAction>> = visible_eps
            .iter()
            .enumerate()
            .map(|(i, &(abs_idx, ep))| {
                let is_current = comic.last_episode_id.as_deref() == Some(ep.id.as_str());
                let is_downloaded = self.core.is_episode_downloaded(&comic.id, &ep.id);
                let download_progress = self.core.episode_download_progress(&comic.id, &ep.id);
                let batch_selected =
                    self.detail_batch_mode && self.detail_batch_selected.contains(&ep.id);
                let on_tap = if self.detail_batch_mode {
                    Some(BiliAction::ToggleDetailBatchEpisode(ep.id.clone()))
                } else {
                    Some(BiliAction::OpenReader {
                        comic_id: comic.id.clone(),
                        episode_index: Some(abs_idx),
                    })
                };
                EpisodeCellModel {
                    label: ep_labels[i].as_str(),
                    is_current,
                    is_read: ep.read,
                    is_locked: ep.access == EpisodeAccess::Locked,
                    has_bookmark: false,
                    is_downloaded,
                    download_progress,
                    batch_selected,
                    enabled: true,
                    on_tap,
                }
            })
            .collect();

        let batch_bar = self.detail_batch_mode.then(|| {
            let mut cacheable = 0usize;
            let mut deletable = 0usize;
            for ep_id in &self.detail_batch_selected {
                if self.core.is_episode_downloaded(&comic.id, ep_id) {
                    deletable += 1;
                } else {
                    cacheable += 1;
                }
            }
            let all_on_page = !visible_eps.is_empty()
                && visible_eps
                    .iter()
                    .all(|(_, ep)| self.detail_batch_selected.contains(&ep.id));
            let all_in_filter = !filtered.is_empty()
                && filtered
                    .iter()
                    .all(|(_, ep)| self.detail_batch_selected.contains(&ep.id));
            SelectionBarModel {
                selected_count: self.detail_batch_selected.len(),
                is_comic: true,
                total_pages,
                all_on_page_selected: all_on_page,
                all_in_filter_selected: all_in_filter,
                cacheable_count: cacheable,
                deletable_count: deletable,
                on_close: BiliAction::ToggleDetailBatchMode,
                on_select_page_all: BiliAction::DetailBatchSelectPageAll,
                on_select_all: BiliAction::DetailBatchSelectPageAll,
                on_delete: (deletable > 0).then_some(BiliAction::DetailBatchDeleteSelected),
                on_cache: (cacheable > 0).then_some(BiliAction::DetailBatchCacheSelected),
            }
        });

        let jump_labels: Vec<String> = if self.detail_jump_open {
            (1..=total_pages).map(|p| format!("{p}")).collect()
        } else {
            Vec::new()
        };
        let jump_entries: Vec<JumpPageEntry<'_, BiliAction>> = jump_labels
            .iter()
            .enumerate()
            .map(|(idx, lbl)| JumpPageEntry {
                page: idx + 1,
                range_label: lbl.as_str(),
                on_select: BiliAction::SetDetailEpisodePage(idx + 1),
            })
            .collect();
        let per_group = t.jump_list_rows_per_screen.max(1);
        let total_groups = total_pages.div_ceil(per_group).max(1);
        let jump_group = self.detail_jump_group.clamp(1, total_groups);

        let synopsis = if comic.description.trim().is_empty() {
            i18n::text_ref("eink_detail_no_synopsis")
        } else {
            comic.description.as_str()
        };

        let model = WorkDetailModel {
            kind: AppKind::Comic,
            status: &self.status_snapshot,
            on_back: BiliAction::NavigateBack,
            on_open_more: None,
            more_open: false,
            cover: self.cover_for(&comic.id),
            title: &comic.title,
            author: &comic.author,
            position_label: pos_label.as_deref(),
            position_pct: Some(pos_pct.as_str()),
            position_progress: Some(
                if comic.chapter_count > 0 {
                    ((u64::from(comic.progress) * 100) / u64::from(comic.chapter_count)).min(100)
                        as u8
                } else {
                    0
                },
            ),
            primary_label: read_label,
            on_primary: BiliAction::OpenReader {
                comic_id: comic.id.clone(),
                episode_index: None,
            },
            in_shelf: comic.favorite,
            on_toggle_shelf: BiliAction::ToggleFavorite(comic.id.clone()),
            on_enter_cache: Some(BiliAction::ToggleDetailBatchMode),
            synopsis_preview: synopsis,
            on_open_synopsis: BiliAction::ToggleDetailSynopsisModal,
            synopsis_modal_text: self.detail_synopsis_open.then_some(synopsis),
            on_close_synopsis: Some(BiliAction::ToggleDetailSynopsisModal),
            meta_rows: &meta_rows,
            filters: &filters,
            active_filter,
            sort: (!is_bookmarks).then_some((self.detail_sort_asc, BiliAction::ToggleDetailSort)),
            batch_bar,
            catalog: if is_bookmarks {
                DetailCatalogContent::Bookmarks(&[])
            } else {
                DetailCatalogContent::Episodes(&ep_cells)
            },
            current_page: if is_bookmarks { 1 } else { cur_page },
            total_pages: if is_bookmarks { 1 } else { total_pages },
            on_prev_page: (cur_page > 1).then_some(BiliAction::DetailEpisodePage(-1)),
            on_next_page: (cur_page < total_pages).then_some(BiliAction::DetailEpisodePage(1)),
            jump_open: self.detail_jump_open,
            on_toggle_jump: (total_pages > 1).then_some(BiliAction::ToggleDetailJump),
            jump_entries: &jump_entries,
            jump_group_page: jump_group,
            on_jump_prev_group: (jump_group > 1)
                .then(|| BiliAction::SetDetailJumpGroup(jump_group - 1)),
            on_jump_next_group: (jump_group < total_groups)
                .then(|| BiliAction::SetDetailJumpGroup(jump_group + 1)),
            toast_msg: self.toast_message.as_deref(),
        };
        render_work_detail_page(ui, &model, strings);
    }

    /// 6. Unified Comic Reader screen (`KS1-I7-ReaderComic` / `KPW6-I7-ReaderComic`).
    fn render_reader(&self, ui: &mut Ui<'_, BiliAction>) {
        if self.reader.is_none() {
            self.render_shelf(ui);
            return;
        }

        let author = self
            .reader
            .as_ref()
            .and_then(|r| self.core.detail_for(&r.comic_id))
            .map(|d| d.comic.author)
            .filter(|a| !a.is_empty());

        let toc_storage;
        let toc: &[TocItem] = if is_toc_tab_active(&self.unified_reader) {
            toc_storage = self.current_reader_toc();
            &toc_storage
        } else {
            &[]
        };

        let content_status = if self.pending_reader_page.is_some() {
            ReaderContentStatus::Loading {
                detail: None,
                cancellable: false,
            }
        } else {
            ReaderContentStatus::Ready
        };
        let extras = ReaderRenderExtras {
            status: &self.status_snapshot,
            author: author.as_deref(),
            discovered_fonts: &[],
            toast_msg: self.toast_message.as_deref(),
            content_status,
            search_highlight: None,
        };

        if self.pending_reader_page.is_some() {
            let t = *ui.theme();
            let chrome_open = self.unified_reader.is_any_menu_open();
            let show_card = self.unified_reader.panel.active_tab == ReaderPanelTab::None
                && !self.unified_reader.panel.drawer.is_open();
            ui.zstack(LayoutStyle::fill(), |ui| {
                if chrome_open {
                    let scene = self.current_page_scene();
                    render_reader_view_mapped(
                        ui,
                        &self.unified_reader,
                        &scene,
                        toc,
                        &extras,
                        i18n::reader_strings(),
                        BiliAction::Reader,
                    );
                } else {
                    ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |_| {});
                    render_toast_overlay_at(ui, self.toast_message.as_deref(), 0);
                }
                if show_card {
                    self.render_reader_loading_card(ui);
                }
            });
            return;
        }

        let scene = self.current_page_scene();
        render_reader_view_mapped(
            ui,
            &self.unified_reader,
            &scene,
            toc,
            &extras,
            i18n::reader_strings(),
            BiliAction::Reader,
        );
    }

    fn render_reader_loading_card(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let Some(session) = self.reader.as_ref() else {
            return;
        };
        let page_idx = session.page_index;
        let label = if self.pipeline.has_page_source(page_idx) {
            i18n::text_ref("read_loading")
        } else {
            i18n::text_ref("eink_reader_loading_page")
        };
        let progress = format!("{} / {}", page_idx + 1, session.total_pages.max(1));
        ui.vstack(
            LayoutStyle::fill()
                .with_align(Align::Center)
                .with_justify(Justify::Center)
                .with_padding(Edges::all(t.margin)),
            |ui| {
                ui.panel(
                    LayoutStyle::default()
                        .with_padding(Edges::vh(t.gap_md, t.margin))
                        .with_gap(t.gap_sm)
                        .with_align(Align::Center),
                    BoxStyle::dashed(Some(t.palette.paper), t.palette.ink, t.control_border)
                        .with_surface_class(SurfaceClass::Binary),
                    |ui| {
                        ui.icon(IconId::Book, t.icon_size + 4, t.palette.ink, false);
                        ui.text(
                            label,
                            TextStyle::new(t.body_size, t.palette.ink)
                                .with_bold(true)
                                .with_align(TextAlign::Center),
                        );
                        ui.text(
                            &progress,
                            TextStyle::new(t.meta_size, t.palette.muted)
                                .with_align(TextAlign::Center),
                        );
                    },
                );
            },
        );
    }

    /// 7. Downloads queue sub-page (reachable from Settings -> Account group & Shelf menu).
    fn render_downloads(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let per_page = if t.scribe { 8 } else { 5 };
        let total_pages = self.core.downloads.len().div_ceil(per_page).max(1);
        let cur_page = self.downloads_page.clamp(1, total_pages);
        let start = (cur_page - 1) * per_page;
        let visible =
            &self.core.downloads[start..self.core.downloads.len().min(start + per_page)];

        let mut dl_hdr = ShellHeader::simple(
            i18n::text_ref("dl_title"),
            Some((IconId::Back, BiliAction::NavigateBack)),
            Some((IconId::Trash, BiliAction::ClearImageCache)),
        );
        if !visible.is_empty() && total_pages > 1 {
            dl_hdr = dl_hdr.with_pager(HeaderPager {
                current_page: cur_page,
                total_pages,
                jump_open: false,
                on_prev: (cur_page > 1).then_some(BiliAction::DownloadsPage(-1)),
                on_open_jump: None,
                on_next: (cur_page < total_pages).then_some(BiliAction::DownloadsPage(1)),
            });
        }

        render_shell_frame(
            ui,
            Some(&self.status_snapshot),
            Some(dl_hdr),
            None,
            self.toast_message.as_deref(),
            |ui| {
                ui.vstack(LayoutStyle::fill(), |ui| {
                    if visible.is_empty() {
                        empty_state(
                            ui,
                            IconId::Download,
                            i18n::text_ref("eink_dl_empty_title"),
                            Some(i18n::text_ref("eink_dl_empty_hint")),
                            Some((
                                i18n::text_ref("eink_dl_go_shelf"),
                                BiliAction::Navigate(Screen::Shelf),
                            )),
                        );
                    } else {
                        let l_resume = i18n::text_ref("dl_resume");
                        let l_pause = i18n::text_ref("dl_pause");
                        let detail_lines: Vec<String> = visible
                            .iter()
                            .map(|rec| {
                                let status_key = match rec.status {
                                    DownloadStatus::Completed => "eink_dl_status_done",
                                    DownloadStatus::Running => "eink_dl_status_active",
                                    DownloadStatus::Queued => "eink_dl_status_queued",
                                    DownloadStatus::Paused => "eink_dl_status_paused",
                                    DownloadStatus::Failed => "eink_dl_status_failed",
                                    DownloadStatus::Cancelled => "eink_dl_status_canceled",
                                };
                                let status_label = i18n::text_ref(status_key);
                                format!(
                                    "{} · {}/{} · {}",
                                    rec.title, rec.completed_pages, rec.total_pages, status_label
                                )
                            })
                            .collect();
                        let queue_items: Vec<TransferQueueItem<'_, BiliAction>> = visible
                            .iter()
                            .zip(detail_lines.iter())
                            .map(|(rec, detail_line)| {
                                let controllable = matches!(
                                    rec.status,
                                    DownloadStatus::Queued
                                        | DownloadStatus::Running
                                        | DownloadStatus::Paused
                                        | DownloadStatus::Failed
                                );
                                let pct = (rec.total_pages > 0).then(|| {
                                    ((rec.completed_pages.saturating_mul(100))
                                        / rec.total_pages.max(1))
                                    .min(100) as u8
                                });
                                TransferQueueItem {
                                    title: &rec.comic_title,
                                    detail: detail_line.as_str(),
                                    progress_pct: pct,
                                    primary_btn: controllable.then(|| QrActionButton {
                                        label: if rec.status == DownloadStatus::Paused {
                                            l_resume
                                        } else {
                                            l_pause
                                        },
                                        icon: None,
                                        primary: false,
                                        enabled: true,
                                        action: Some(BiliAction::ToggleDownloadPause(
                                            rec.id.clone(),
                                        )),
                                    }),
                                    trailing_icon: controllable.then(|| {
                                        (IconId::Close, BiliAction::CancelDownload(rec.id.clone()))
                                    }),
                                }
                            })
                            .collect();
                        render_transfer_queue(ui, &queue_items);
                    }
                });
            },
        );
    }

    /// 8. Dedicated QR Login screen (`render_qr_action_card`, white-backed QR 340/250, P9).
    fn render_qr_login(&self, ui: &mut Ui<'_, BiliAction>) {
        let btn_qr = i18n::text_ref("auth_refresh_qr");
        let btn_sleep = i18n::text_ref("eink_acct_preview_sleep");
        let btn_logout = i18n::text_ref("eink_acct_logout");

        let mut buttons = vec![QrActionButton {
            label: btn_qr,
            icon: Some(IconId::Refresh),
            primary: true,
            enabled: true,
            action: Some(BiliAction::RefreshQr),
        }];
        if self.core.signed_in {
            buttons.push(QrActionButton {
                label: btn_logout,
                icon: Some(IconId::Close),
                primary: false,
                enabled: true,
                action: Some(BiliAction::SignOut),
            });
        } else {
            buttons.push(QrActionButton {
                label: btn_sleep,
                icon: Some(IconId::Power),
                primary: false,
                enabled: true,
                action: Some(BiliAction::EnterSleepCover),
            });
        }

        let substatus = match self.core.wallet_summary.as_deref() {
            Some(wallet) => format!("{} · {wallet}", self.core.account_name),
            None => format!(
                "{} · {}",
                self.core.account_name,
                i18n::text_ref("eink_qr_steps")
            ),
        };

        render_shell_frame(
            ui,
            Some(&self.status_snapshot),
            Some(ShellHeader {
                title: i18n::text_ref("eink_qr_title"),
                left: Some((IconId::Back, BiliAction::NavigateBack)),
                pager: None,
                right: vec![HeaderAction::Icon {
                    icon: IconId::Refresh,
                    active: false,
                    inverted: false,
                    action: BiliAction::RefreshQr,
                }],
            }),
            None,
            self.toast_message.as_deref(),
            |ui| {
                render_qr_action_card(
                    ui,
                    QrActionCardModel {
                        heading: "",
                        qr_image: self.qr_image.clone(),
                        placeholder_icon: IconId::Lock,
                        status: &self.core.qr_status,
                        substatus: Some(substatus.as_str()),
                        compact_inline: false,
                        buttons: &buttons,
                    },
                    None,
                );
            },
        );
    }

    /// 9. Canonical Settings screen (`KS1-P2-Settings` two panes / `KPW6-P2-Settings` two levels).
    fn render_settings(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let strings = i18n::shell_strings();
        let nav_tabs = Self::build_nav_tabs();

        let dl_count = i18n::format(
            "eink_settings_downloads_count",
            &[("count", self.core.downloads.len().to_string())],
        );
        let account_sub = self
            .core
            .wallet_summary
            .as_deref()
            .unwrap_or(self.core.qr_status.as_str());
        let account_value = if self.core.signed_in {
            self.core.account_name.clone()
        } else {
            format!(
                "{} · {}",
                self.core.account_name,
                i18n::text_ref("eink_settings_qr_login")
            )
        };

        let mut account_rows = vec![
            SettingRow::Value {
                title: i18n::text_ref("eink_settings_account_status"),
                sub: Some(account_sub),
                value: account_value,
                kind: ValueKind::Open(BiliAction::Navigate(Screen::QrLogin)),
            },
            SettingRow::Value {
                title: i18n::text_ref("eink_settings_downloads"),
                sub: Some(i18n::text_ref("eink_settings_downloads_sub")),
                value: dl_count,
                kind: ValueKind::Open(BiliAction::Navigate(Screen::Downloads)),
            },
            SettingRow::Value {
                title: i18n::text_ref("eink_acct_sync_shelf"),
                sub: None,
                value: i18n::text("acct_refresh"),
                kind: ValueKind::RunNow(BiliAction::SyncShelf),
            },
        ];
        if self.core.signed_in {
            account_rows.push(SettingRow::Value {
                title: i18n::text_ref("eink_acct_logout"),
                sub: None,
                value: String::new(),
                kind: ValueKind::Danger(BiliAction::OpenLogoutDialog),
            });
        }

        let cache_bytes = self.core.storage_usage_bytes;
        let cached_pages = self.pipeline.cached_page_count();
        let cache_label_owned = if cache_bytes > 0 {
            let kib = cache_bytes / 1024;
            Some(if kib >= 1024 {
                format!("{:.1} MB", (kib as f64) / 1024.0)
            } else {
                format!("{kib} KB")
            })
        } else if cached_pages > 0 {
            Some(i18n::format(
                "common_pages",
                &[("count", cached_pages.to_string())],
            ))
        } else {
            None
        };

        let device_label = format!(
            "{} ({}x{})",
            t.profile.name(),
            t.logical_width,
            t.logical_height
        );
        let shared_fonts_label = if self.font_source_label.is_empty() {
            crate::eink_ui::fonts::fallback_shared_fonts_summary(&self.core.config.data_dir)
        } else {
            self.font_source_label.clone()
        };

        let shared_state = SharedSettingsState {
            kind: AppKind::Comic,
            is_scribe: t.scribe,
            supports_frontlight: self.core.frontlight.capabilities().brightness,
            supports_warmth: self.core.frontlight.capabilities().warmth,
            use_tap_zones: true,
            dark_mode: self.core.prefs.dark_mode,
            on_toggle_dark: BiliAction::ToggleDarkMode,
            brightness: self.core.frontlight.brightness(),
            on_set_brightness: BiliAction::SetBrightness,
            warmth: self.core.frontlight.warmth(),
            on_set_warmth: BiliAction::SetWarmth,
            refresh_preset: self.core.prefs.refresh_preset,
            on_select_refresh: BiliAction::SelectRefreshPresetIndex,
            full_refresh_every: self.core.prefs.full_refresh_every,
            on_select_full_refresh: BiliAction::SelectFullRefreshIndex,
            nav_full_refresh: self.core.prefs.nav_full_refresh,
            on_toggle_nav_full_refresh: BiliAction::ToggleNavFullRefresh,
            rotated_180: self.core.prefs.portrait_rotated_180,
            on_toggle_rotate_180: BiliAction::TogglePortrait180,
            tap_zone_label: tap_zone_label_for(self.core.prefs.tap_zone_preset, strings),
            on_open_tap_zones: BiliAction::OpenTapZonesDialog,
            tap_cover_open_reader: self.core.prefs.tap_cover_open_reader,
            on_toggle_tap_cover_open_reader: BiliAction::ToggleTapCoverOpenReader,
            font_dir_summary: None,
            comic_smart_crop: self.core.prefs.smart_crop,
            on_toggle_comic_smart_crop: BiliAction::ToggleSmartCrop,
            comic_split_spread: self.core.prefs.split_wide,
            comic_split_spread_disabled: self.core.prefs.reading_mode == ReadingMode::VerticalStrip,
            on_toggle_comic_split_spread: BiliAction::ToggleSplitWide,
            sleep_cover: self.core.prefs.sleep_cover_enabled,
            on_toggle_sleep_cover: BiliAction::ToggleSleepCover,
            keep_awake: self.core.prefs.keep_awake,
            on_toggle_keep_awake: BiliAction::ToggleKeepAwake,
            local_import_summary: i18n::text("eink_settings_import_ready"),
            on_import_local: BiliAction::ImportLocalComics,
            cache_size_label: cache_label_owned.as_deref(),
            on_open_clear_cache: BiliAction::OpenClearCacheDialog,
            device_label,
            shared_fonts_label,
            app_version: format!("v{}", env!("CARGO_PKG_VERSION")),
        };

        let mut groups = Vec::with_capacity(6);
        groups.push(SettingsGroup {
            title: i18n::text_ref("eink_settings_account_group"),
            summary: Some(self.core.account_name.clone()),
            rows: account_rows,
        });
        groups.extend(build_shared_settings_groups(&shared_state, strings));

        let model = SettingsPageModel {
            status: &self.status_snapshot,
            nav_tabs: &nav_tabs,
            settings_nav_idx: 3,
            groups: &groups,
            active_group: self.settings_active_group,
            on_select_group: BiliAction::SelectSettingsGroup,
            on_back_to_index: BiliAction::CloseSettingsGroup,
            on_request_exit: BiliAction::OpenExitDialog,
            toast_msg: self.toast_message.as_deref(),
        };

        let any_dialog = self.show_tap_zones_dialog
            || self.show_clear_cache_dialog
            || self.show_logout_dialog
            || self.show_exit_dialog;

        if !any_dialog {
            render_settings_page(ui, &model, strings);
            return;
        }

        ui.zstack(LayoutStyle::fill(), |ui| {
            render_settings_page(ui, &model, strings);

            if self.show_tap_zones_dialog {
                render_tap_zone_dialog(
                    ui,
                    self.core.prefs.tap_zone_preset,
                    BiliAction::SelectTapZonePreset,
                    BiliAction::CloseSettingsDialogs,
                    strings,
                );
            } else if self.show_clear_cache_dialog {
                let body = strings
                    .settings
                    .clear_cache_body(true, cache_label_owned.as_deref().unwrap_or("0 KB"));
                render_confirm_dialog(
                    ui,
                    ConfirmDialogModel {
                        title: &strings.settings.clear_cache_title,
                        body: &body,
                        cancel_label: Some(&strings.common.cancel),
                        confirm_label: &strings.settings.clear_cache,
                        on_cancel: Some(BiliAction::CloseSettingsDialogs),
                        on_confirm: BiliAction::ConfirmClearCache,
                        on_backdrop: BiliAction::CloseSettingsDialogs,
                    },
                );
            } else if self.show_logout_dialog {
                render_confirm_dialog(
                    ui,
                    ConfirmDialogModel {
                        title: &strings.settings.logout_title,
                        body: i18n::text_ref("eink_settings_logout_body"),
                        cancel_label: Some(&strings.common.cancel),
                        confirm_label: &strings.settings.logout_confirm,
                        on_cancel: Some(BiliAction::CloseSettingsDialogs),
                        on_confirm: BiliAction::SignOut,
                        on_backdrop: BiliAction::CloseSettingsDialogs,
                    },
                );
            } else if self.show_exit_dialog {
                render_confirm_dialog(
                    ui,
                    ConfirmDialogModel {
                        title: &strings.settings.exit_title,
                        body: &strings.settings.exit_body,
                        cancel_label: Some(&strings.common.cancel),
                        confirm_label: &strings.common.exit,
                        on_cancel: Some(BiliAction::CloseSettingsDialogs),
                        on_confirm: BiliAction::Quit,
                        on_backdrop: BiliAction::CloseSettingsDialogs,
                    },
                );
            }
        });
    }

    /// 10. Full-screen Sleep Cover (`KS1-P3-Sleep` / `KPW6-P3-Sleep`).
    fn render_sleep(&self, ui: &mut Ui<'_, BiliAction>) {
        let (title, subtitle, cover) = self.current_sleep_cover();
        render_sleep_cover(
            ui,
            SleepCoverModel {
                title: &title,
                subtitle: Some(&subtitle),
                cover,
            },
            i18n::shell_strings(),
        );
    }

    fn close_all_settings_dialogs(&mut self) {
        self.show_tap_zones_dialog = false;
        self.show_clear_cache_dialog = false;
        self.show_logout_dialog = false;
        self.show_exit_dialog = false;
    }

    fn record_recent_query(&mut self, query: &str) {
        let q = query.trim();
        if q.is_empty() {
            return;
        }
        self.recent_queries.retain(|existing| existing != q);
        self.recent_queries.insert(0, q.to_owned());
        self.recent_queries.truncate(8);
    }

    fn push_nav_back(&mut self, from: Screen) {
        if from != Screen::Sleep && self.nav_back_stack.last().copied() != Some(from) {
            self.nav_back_stack.push(from);
        }
    }

    const fn default_back_screen(screen: Screen) -> Screen {
        match screen {
            Screen::Downloads | Screen::QrLogin => Screen::Settings,
            _ => Screen::Shelf,
        }
    }

    fn transition_to_screen(
        &mut self,
        target: Screen,
        is_back: bool,
        ctx: &mut AppContext<BiliAction>,
    ) {
        if self.screen == Screen::Reader && target != Screen::Reader {
            self.flush_reading_progress();
            self.clear_pending_reader_page();
            ctx.cancel_timer(PAGE_LOAD_POLL_TIMER_ID);
        }
        self.refresh_status_snapshot();
        self.sort_popover_open = false;
        self.shelf_filter_overflow_open = false;
        self.shelf_jump_open = false;
        self.search_jump_open = false;
        self.detail_jump_open = false;
        self.detail_synopsis_open = false;
        self.detail_batch_mode = false;
        self.detail_batch_selected.clear();
        self.close_all_settings_dialogs();
        self.toast_message = None;
        let prev = self.screen;
        if !is_back {
            if matches!(
                target,
                Screen::Shelf | Screen::Explore | Screen::Rank | Screen::Settings
            ) {
                self.nav_back_stack.clear();
            } else if prev != target {
                self.push_nav_back(prev);
            }
        }
        self.screen = target;
        if matches!(
            target,
            Screen::Downloads | Screen::Settings | Screen::QrLogin | Screen::Detail
        ) {
            self.core.finish_deferred_startup();
        }
        if target == Screen::QrLogin {
            self.ensure_qr_ready();
            if self.backend.is_online_capable() && self.core.signed_in {
                let _ = self.backend.send(BackendCommand::LoadWallet);
            }
        }
        if target == Screen::Settings {
            self.core.storage_usage_bytes = self.core.compute_cache_usage_bytes();
            if !is_back && prev != Screen::Settings {
                self.settings_active_group = None;
            }
            if self.backend.is_online_capable() && self.core.signed_in {
                let _ = self.backend.send(BackendCommand::LoadWallet);
            }
        }
        if target == Screen::Explore
            && !self
                .core
                .online_explore_by_tab
                .contains_key(&self.explore_tab)
            && self.backend.is_online_capable()
        {
            let _ = self.backend.send(BackendCommand::LoadExplore {
                tab: self.explore_tab,
            });
        }
        if target == Screen::Rank
            && !self.core.online_explore_by_tab.contains_key(&self.rank_tab)
            && self.backend.is_online_capable()
        {
            let _ = self
                .backend
                .send(BackendCommand::LoadExplore { tab: self.rank_tab });
        }
        if target == Screen::Search {
            self.ensure_search_placeholder();
            if !is_back || self.search_input.text().trim().is_empty() {
                let title = i18n::text("eink_search_title");
                self.search_input.open_ime(
                    &mut self.ime,
                    SearchFieldTarget::Catalog,
                    &title,
                    false,
                );
            } else {
                self.ime.close();
                self.search_input.set_focused(false);
            }
        } else {
            self.ime.close();
            self.search_input.set_focused(false);
        }
        let intent = if self.core.prefs.nav_full_refresh && prev != target {
            RefreshIntent::CleanFlash
        } else {
            RefreshIntent::UiNormal
        };
        ctx.request_refresh(intent);
    }
}

impl EinkApp for BiliEinkApp {
    type Action = BiliAction;

    fn update(&mut self, action: BiliAction, ctx: &mut AppContext<BiliAction>) {
        match action {
            BiliAction::Navigate(target) => {
                self.transition_to_screen(target, false, ctx);
            }
            BiliAction::NavigateBack => {
                let target = self
                    .nav_back_stack
                    .pop()
                    .unwrap_or_else(|| Self::default_back_screen(self.screen));
                self.transition_to_screen(target, true, ctx);
            }
            BiliAction::SetShelfFilter(filter) => {
                self.shelf_filter = filter;
                self.shelf_page = 1;
                self.sort_popover_open = false;
                self.shelf_filter_overflow_open = false;
                self.shelf_jump_open = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleSortPopover => {
                self.sort_popover_open = !self.sort_popover_open;
                self.shelf_filter_overflow_open = false;
                self.shelf_jump_open = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetShelfSort(sort) => {
                self.shelf_sort = sort;
                self.shelf_page = 1;
                self.sort_popover_open = false;
                self.shelf_jump_open = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleShelfShowProgress => {
                self.core.prefs.shelf_show_progress = !self.core.prefs.shelf_show_progress;
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleShelfShowBadge => {
                self.core.prefs.shelf_show_badge = !self.core.prefs.shelf_show_badge;
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleShelfFilterOverflow => {
                self.shelf_filter_overflow_open = !self.shelf_filter_overflow_open;
                self.sort_popover_open = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ShelfPage(delta) => {
                ctx.cancel_timer(COVER_REFRESH_TIMER_ID);
                let per_page = self.shelf_per_page();
                let total_pages = self
                    .core
                    .filtered_shelf_comics(self.shelf_filter, self.shelf_sort)
                    .len()
                    .div_ceil(per_page)
                    .max(1);
                let next = (self.shelf_page as i32 + delta).clamp(1, total_pages as i32) as usize;
                if next != self.shelf_page {
                    self.shelf_page = next;
                    self.sort_popover_open = false;
                    self.shelf_jump_open = false;
                    let _ = self.prewarm_shelf_covers();
                    ctx.request_refresh(RefreshIntent::FastUi);
                }
            }
            BiliAction::SetShelfPage(page) => {
                ctx.cancel_timer(COVER_REFRESH_TIMER_ID);
                let per_page = self.shelf_per_page();
                let total_pages = self
                    .core
                    .filtered_shelf_comics(self.shelf_filter, self.shelf_sort)
                    .len()
                    .div_ceil(per_page)
                    .max(1);
                self.shelf_page = page.clamp(1, total_pages);
                self.shelf_jump_open = false;
                let _ = self.prewarm_shelf_covers();
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::FlushCoverRefresh => {
                if self.screen == Screen::Shelf {
                    ctx.request_refresh(RefreshIntent::FastUi);
                }
            }
            BiliAction::ToggleShelfJump => {
                self.shelf_jump_open = !self.shelf_jump_open;
                self.shelf_jump_group = 1;
                self.sort_popover_open = false;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::SetShelfJumpGroup(g) => {
                self.shelf_jump_group = g.max(1);
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::SetExploreTab(tab) => {
                self.explore_tab = tab;
                self.explore_page = 1;
                if self.backend.is_online_capable()
                    && !self.core.online_explore_by_tab.contains_key(&tab)
                {
                    let _ = self.backend.send(BackendCommand::LoadExplore { tab });
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ExplorePage(delta) => {
                self.explore_page = (self.explore_page as i32 + delta).max(1) as usize;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::SetRankTab(tab) => {
                self.rank_tab = tab;
                self.rank_page = 1;
                if self.backend.is_online_capable()
                    && !self.core.online_explore_by_tab.contains_key(&tab)
                {
                    let _ = self.backend.send(BackendCommand::LoadExplore { tab });
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::RankPage(delta) => {
                self.rank_page = (self.rank_page as i32 + delta).max(1) as usize;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::FocusSearch => {
                self.ensure_search_placeholder();
                self.search_jump_open = false;
                let title = i18n::text("eink_search_title");
                self.search_input
                    .open_ime(&mut self.ime, SearchFieldTarget::Catalog, &title, false);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ClearSearch => {
                self.search_input.clear();
                self.ime.input.clear();
                self.core.online_search = None;
                self.search_page = 1;
                self.search_jump_open = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ClearRecentQueries => {
                self.recent_queries.clear();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ApplyRecentQuery(query) => {
                self.ensure_search_placeholder();
                self.search_input.clear();
                let _ = self.search_input.insert_str(&query);
                self.ime.close();
                self.search_input.set_focused(false);
                self.search_page = 1;
                self.search_jump_open = false;
                self.record_recent_query(&query);
                if self.backend.is_online_capable() && !query.trim().is_empty() {
                    let _ = self.backend.send(BackendCommand::SearchCatalog { query });
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetSearchPage(page) => {
                self.search_page = page.max(1);
                self.search_jump_open = false;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::ToggleSearchJump => {
                self.search_jump_open = !self.search_jump_open;
                self.search_jump_group = 1;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::SetSearchJumpGroup(g) => {
                self.search_jump_group = g.max(1);
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::ImeKey(ka) => {
                let dict = bundled_dictionary_in(Some(&self.core.config.data_dir));
                let is_submit = matches!(ka, KeyboardAction::Submit);
                let outcome = self.search_input.apply_ime_action(&mut self.ime, dict, &ka);
                self.search_page = 1;
                if is_submit {
                    let trimmed = self.search_input.text().trim().to_owned();
                    self.record_recent_query(&trimmed);
                    if self.backend.is_online_capable() && !trimmed.is_empty() {
                        let _ = self
                            .backend
                            .send(BackendCommand::SearchCatalog { query: trimmed });
                    }
                }
                let refresh = if matches!(outcome, KeyboardOutcome::Changed) {
                    RefreshIntent::FastUi
                } else {
                    RefreshIntent::UiNormal
                };
                ctx.request_refresh(refresh);
            }
            BiliAction::OpenDetail(comic_id) => {
                self.core.finish_deferred_startup();
                self.refresh_status_snapshot();
                self.sort_popover_open = false;
                self.shelf_jump_open = false;
                self.ime.close();
                self.search_input.set_focused(false);
                self.ensure_cover_loaded(&comic_id);
                if self.backend.is_online_capable() {
                    let _ = self.backend.send(BackendCommand::LoadDetail {
                        comic_id: comic_id.clone(),
                    });
                }
                self.selected_comic_id = Some(comic_id);
                self.detail_filter = DetailFilter::All;
                self.detail_sort_asc = true;
                self.detail_episode_page = 1;
                self.detail_jump_open = false;
                self.detail_jump_group = 1;
                self.detail_synopsis_open = false;
                self.detail_batch_mode = false;
                self.detail_batch_selected.clear();
                let prev = self.screen;
                if prev != Screen::Detail {
                    self.push_nav_back(prev);
                }
                self.screen = Screen::Detail;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetDetailFilter(filter) => {
                self.detail_filter = filter;
                self.detail_episode_page = 1;
                self.detail_jump_open = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleDetailSort => {
                self.detail_sort_asc = !self.detail_sort_asc;
                self.detail_episode_page = 1;
                self.detail_jump_open = false;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::DetailEpisodePage(delta) => {
                self.detail_episode_page = (self.detail_episode_page as i32 + delta).max(1) as usize;
                self.detail_jump_open = false;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::SetDetailEpisodePage(page) => {
                self.detail_episode_page = page.max(1);
                self.detail_jump_open = false;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::ToggleDetailJump => {
                self.detail_jump_open = !self.detail_jump_open;
                self.detail_jump_group = 1;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::SetDetailJumpGroup(g) => {
                self.detail_jump_group = g.max(1);
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::ToggleDetailSynopsisModal => {
                self.detail_synopsis_open = !self.detail_synopsis_open;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleDetailBatchMode => {
                self.detail_batch_mode = !self.detail_batch_mode;
                self.detail_batch_selected.clear();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleDetailBatchEpisode(ep_id) => {
                if !self.detail_batch_selected.remove(&ep_id) {
                    self.detail_batch_selected.insert(ep_id);
                }
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::DetailBatchSelectPageAll => {
                if let Some(comic_id) = self.selected_comic_id.as_deref()
                    && let Some(detail) = self.core.detail_for(comic_id)
                {
                    let per_page = Self::detail_episodes_per_page(ctx.theme().scribe);
                    let filtered = self.filtered_detail_episodes(&detail);
                    let total_pages = filtered.len().div_ceil(per_page).max(1);
                    let cur_page = self.detail_episode_page.clamp(1, total_pages);
                    let start = (cur_page - 1) * per_page;
                    let page_ids: Vec<String> = filtered
                        [start..filtered.len().min(start + per_page)]
                        .iter()
                        .map(|(_, ep)| ep.id.clone())
                        .collect();
                    let all_selected = !page_ids.is_empty()
                        && page_ids
                            .iter()
                            .all(|id| self.detail_batch_selected.contains(id));
                    if all_selected {
                        for id in page_ids {
                            self.detail_batch_selected.remove(&id);
                        }
                    } else {
                        for id in page_ids {
                            self.detail_batch_selected.insert(id);
                        }
                    }
                }
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::DetailBatchCacheSelected => {
                if let Some(comic_id) = self.selected_comic_id.clone()
                    && let Some(detail) = self.core.detail_for(&comic_id)
                {
                    let selected: Vec<String> =
                        self.detail_batch_selected.iter().cloned().collect();
                    let mut queued = 0usize;
                    for ep in &detail.episodes {
                        if selected.contains(&ep.id)
                            && !self.core.is_episode_downloaded(&comic_id, &ep.id)
                        {
                            let _ = self.core.queue_episode_download(&detail.comic, ep);
                            if self.backend.is_online_capable() && self.core.signed_in {
                                let _ = self.backend.send(BackendCommand::EnqueueDownload {
                                    comic: detail.comic.clone(),
                                    episode: ep.clone(),
                                });
                            }
                            queued += 1;
                        }
                    }
                    self.detail_batch_mode = false;
                    self.detail_batch_selected.clear();
                    if queued > 0 {
                        let msg = i18n::format(
                            "eink_detail_batch_queued",
                            &[("count", queued.to_string())],
                        );
                        self.show_toast(msg, ctx);
                    }
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::DetailBatchDeleteSelected => {
                if let Some(comic_id) = self.selected_comic_id.clone() {
                    let selected: Vec<String> =
                        self.detail_batch_selected.iter().cloned().collect();
                    let mut deleted = 0usize;
                    for ep_id in &selected {
                        if self.core.remove_episode_download(&comic_id, ep_id) {
                            deleted += 1;
                        }
                    }
                    self.detail_batch_mode = false;
                    self.detail_batch_selected.clear();
                    if deleted > 0 {
                        let msg = i18n::format(
                            "eink_detail_batch_deleted",
                            &[("count", deleted.to_string())],
                        );
                        self.show_toast(msg, ctx);
                    }
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleFavorite(comic_id) => {
                let fav = self.core.toggle_favorite(&comic_id);
                if self.backend.is_online_capable() && self.core.signed_in {
                    let _ = self.backend.send(BackendCommand::ToggleFavorite {
                        comic_id,
                        favorite: fav,
                    });
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::DownloadComic(comic_id) => {
                if let Some(detail) = self.core.detail_for(&comic_id)
                    && let Some(ep) = detail.episodes.first()
                {
                    let _ = self.core.queue_episode_download(&detail.comic, ep);
                    if self.backend.is_online_capable() && self.core.signed_in {
                        let _ = self.backend.send(BackendCommand::EnqueueDownload {
                            comic: detail.comic.clone(),
                            episode: ep.clone(),
                        });
                    }
                    let msg = i18n::format("eink_dl_queued_toast", &[("title", ep.title.clone())]);
                    self.show_toast(msg, ctx);
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::OpenReader {
                comic_id,
                episode_index,
            } => {
                self.sort_popover_open = false;
                self.shelf_jump_open = false;
                let prev = self.screen;
                self.open_reader_session(&comic_id, episode_index);
                if self.screen == Screen::Reader && prev != Screen::Reader {
                    self.push_nav_back(prev);
                }
                self.sync_page_load_timer(ctx);
                let intent = if self.pending_reader_page.is_some() {
                    RefreshIntent::FastUi
                } else {
                    RefreshIntent::UiNormal
                };
                ctx.request_refresh(intent);
            }
            BiliAction::Reader(reader_action) => {
                self.apply_reader_action(reader_action, ctx);
            }
            BiliAction::ReaderNextPage => {
                let act = self.reader_ctrl.step_next(ReaderTurnIntent::Tap);
                self.apply_comic_action(act, ctx);
            }
            BiliAction::ReaderPrevPage => {
                let act = self.reader_ctrl.step_prev(ReaderTurnIntent::Tap);
                self.apply_comic_action(act, ctx);
            }
            BiliAction::ReaderToggleChrome => {
                if self.unified_reader.panel.drawer.is_open()
                    || self.unified_reader.panel.active_tab != ReaderPanelTab::None
                {
                    self.unified_reader.panel.drawer = ReaderDrawerState::Closed;
                    self.unified_reader.panel.active_tab = ReaderPanelTab::None;
                } else {
                    let next = !self.unified_reader.chrome_visible();
                    if next {
                        self.refresh_status_snapshot();
                    }
                    self.unified_reader.set_chrome_visible(next);
                }
                self.sync_overlay_from_unified_reader();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ReaderSetOverlay(overlay) => {
                self.refresh_status_snapshot();
                self.reader_overlay = overlay;
                match overlay {
                    ReaderOverlay::None => {
                        self.unified_reader.panel.active_tab = ReaderPanelTab::None;
                        self.unified_reader.panel.drawer = ReaderDrawerState::Closed;
                    }
                    ReaderOverlay::Episodes => {
                        self.reader_episode_page = 1;
                        self.unified_reader.set_chrome_visible(true);
                        self.unified_reader.panel.active_tab = ReaderPanelTab::None;
                        self.unified_reader.panel.drawer =
                            ReaderDrawerState::Open(ReaderDrawerTab::Toc);
                        self.unified_reader.panel.toc_page = 0;
                    }
                    ReaderOverlay::Settings => {
                        self.unified_reader.set_chrome_visible(true);
                        self.unified_reader.panel.drawer = ReaderDrawerState::Closed;
                        self.unified_reader.panel.active_tab = ReaderPanelTab::ModeSettings;
                    }
                    ReaderOverlay::Frontlight | ReaderOverlay::RefreshPolicy => {
                        self.unified_reader.set_chrome_visible(true);
                        self.unified_reader.panel.drawer = ReaderDrawerState::Closed;
                        self.unified_reader.panel.active_tab = ReaderPanelTab::Display;
                    }
                }
                self.sync_overlay_from_unified_reader();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ReaderSelectEpisode(ep_idx) => {
                if let Some(comic_id) = self.reader.as_ref().map(|r| r.comic_id.clone()) {
                    self.open_reader_session(&comic_id, Some(ep_idx));
                }
                self.sync_page_load_timer(ctx);
                let intent = if self.pending_reader_page.is_some() {
                    RefreshIntent::FastUi
                } else {
                    RefreshIntent::UiNormal
                };
                ctx.request_refresh(intent);
            }
            BiliAction::ReaderEpisodePage(delta) => {
                self.reader_episode_page =
                    (self.reader_episode_page as i32 + delta).max(1) as usize;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::SetReadingMode(mode) => {
                self.core.prefs.reading_mode = mode;
                if mode == ReadingMode::RightToLeft {
                    self.core.prefs.direction = PageDirection::RightToLeft;
                } else if mode == ReadingMode::LeftToRight {
                    self.core.prefs.direction = PageDirection::LeftToRight;
                }
                self.reader_ctrl.set_mode(mode);
                self.sync_unified_reader_from_session();
                self.core.save_preferences();
                self.refresh_current_reader_page();
                self.sync_page_load_timer(ctx);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetPageDirection(dir) => {
                self.core.prefs.direction = dir;
                let mode = match dir {
                    PageDirection::RightToLeft => ReadingMode::RightToLeft,
                    PageDirection::LeftToRight => ReadingMode::LeftToRight,
                };
                self.core.prefs.reading_mode = mode;
                self.reader_ctrl.set_mode(mode);
                self.sync_unified_reader_from_session();
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetFitMode(fit) => {
                self.core.prefs.fit = fit;
                self.core.save_preferences();
                let current = self.reader.as_ref().map(|r| (r.page_index, r.total_pages));
                let opts = self.current_comic_image_options();
                self.pipeline.reconfigure_with_options(
                    self.core.surface_geom,
                    fit,
                    self.core.prefs.dither,
                    self.core.prefs.dark_mode,
                    opts,
                    current,
                );
                self.refresh_current_reader_page();
                self.sync_page_load_timer(ctx);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetSpatialDither(dither) => {
                self.core.prefs.dither = dither;
                self.core.save_preferences();
                let current = self.reader.as_ref().map(|r| (r.page_index, r.total_pages));
                let opts = self.current_comic_image_options();
                self.pipeline.reconfigure_with_options(
                    self.core.surface_geom,
                    self.core.prefs.fit,
                    dither,
                    self.core.prefs.dark_mode,
                    opts,
                    current,
                );
                self.refresh_current_reader_page();
                self.sync_page_load_timer(ctx);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleSmartCrop => {
                self.core.prefs.smart_crop = !self.core.prefs.smart_crop;
                self.core.save_preferences();
                let current = self.reader.as_ref().map(|r| (r.page_index, r.total_pages));
                let opts = self.current_comic_image_options();
                self.pipeline.reconfigure_with_options(
                    self.core.surface_geom,
                    self.core.prefs.fit,
                    self.core.prefs.dither,
                    self.core.prefs.dark_mode,
                    opts,
                    current,
                );
                self.sync_unified_reader_from_session();
                self.refresh_current_reader_page();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleSplitWide => {
                self.core.prefs.split_wide = !self.core.prefs.split_wide;
                self.core.save_preferences();
                self.sync_unified_reader_from_session();
                self.refresh_current_reader_page();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetZoom(pct) => {
                let factor = (f32::from(pct) / 100.0).clamp(1.0, 3.0);
                let (cw, ch) = self.core.surface_geom.canvas_size();
                self.reader_ctrl.zoom_pan.set_zoom(factor, cw, ch);
                self.refresh_current_reader_page();
                self.sync_page_load_timer(ctx);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SelectSettingsGroup(idx) => {
                self.settings_active_group = Some(idx);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::CloseSettingsGroup => {
                self.settings_active_group = None;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SelectRefreshPresetIndex(idx) => {
                let preset = index_to_refresh_preset(idx);
                self.core.prefs.refresh_preset = preset;
                self.unified_reader.panel.display.refresh_preset = preset;
                ctx.set_refresh_policy(self.core.prefs.to_refresh_policy());
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SelectFullRefreshIndex(idx) => {
                let every = FULL_REFRESH_INTERVALS.get(idx).copied().unwrap_or(6);
                self.core.prefs.full_refresh_every = every;
                self.unified_reader.panel.display.full_refresh_every = every;
                ctx.set_refresh_policy(self.core.prefs.to_refresh_policy());
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleNavFullRefresh => {
                self.core.prefs.nav_full_refresh = !self.core.prefs.nav_full_refresh;
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::TogglePortrait180 => {
                self.core.prefs.portrait_rotated_180 = !self.core.prefs.portrait_rotated_180;
                self.unified_reader.panel.display.rotation =
                    Self::effective_display_rotation(&self.core);
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            BiliAction::ToggleKeepAwake => {
                self.core.prefs.keep_awake = !self.core.prefs.keep_awake;
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::OpenTapZonesDialog => {
                self.close_all_settings_dialogs();
                self.show_tap_zones_dialog = true;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SelectTapZonePreset(preset) => {
                self.core.prefs.tap_zone_preset = preset;
                self.reader_ctrl.set_tap_zone_preset(preset);
                self.unified_reader.set_tap_zone_preset(preset);
                self.core.save_preferences();
                self.show_tap_zones_dialog = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ImportLocalComics => {
                self.show_toast(i18n::text("eink_settings_import_toast"), ctx);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::OpenClearCacheDialog => {
                self.close_all_settings_dialogs();
                self.show_clear_cache_dialog = true;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ConfirmClearCache => {
                self.show_clear_cache_dialog = false;
                self.pipeline.clear_all();
                self.core.clear_persisted_cache();
                self.show_toast(i18n::text("eink_acct_cache_cleared"), ctx);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::OpenLogoutDialog => {
                self.close_all_settings_dialogs();
                self.show_logout_dialog = true;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::OpenExitDialog => {
                self.close_all_settings_dialogs();
                self.show_exit_dialog = true;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::CloseSettingsDialogs => {
                self.close_all_settings_dialogs();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetBrightness(level) => {
                let clamped = self.core.frontlight.set_brightness(level);
                self.core.prefs.brightness = clamped;
                self.unified_reader.panel.display.set_brightness(clamped);
                ctx.set_frontlight(Some(clamped), None);
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetWarmth(level) => {
                let clamped = self.core.frontlight.set_warmth(level);
                self.core.prefs.warmth = clamped;
                self.unified_reader.panel.display.set_warmth(clamped);
                ctx.set_frontlight(None, Some(clamped));
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetFrontlightPreset(b, w) => {
                let cb = self.core.frontlight.set_brightness(b);
                let cw = self.core.frontlight.set_warmth(w);
                self.core.prefs.brightness = cb;
                self.core.prefs.warmth = cw;
                self.unified_reader.panel.display.set_brightness(cb);
                self.unified_reader.panel.display.set_warmth(cw);
                ctx.set_frontlight(Some(cb), Some(cw));
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetRefreshPreset(preset) => {
                self.core.prefs.refresh_preset = preset;
                self.unified_reader.panel.display.refresh_preset = preset;
                ctx.set_refresh_policy(self.core.prefs.to_refresh_policy());
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetFullRefreshEvery(n) => {
                self.core.prefs.full_refresh_every = n.min(20);
                self.unified_reader.panel.display.full_refresh_every =
                    self.core.prefs.full_refresh_every;
                ctx.set_refresh_policy(self.core.prefs.to_refresh_policy());
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ManualCleanFlash => {
                self.reader_overlay = ReaderOverlay::None;
                self.unified_reader.set_chrome_visible(false);
                self.reader_chrome_visible = false;
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            BiliAction::ToggleDarkMode => {
                self.core.prefs.dark_mode = !self.core.prefs.dark_mode;
                self.unified_reader.panel.display.dark_mode = self.core.prefs.dark_mode;
                ctx.set_dark_mode(self.core.prefs.dark_mode);
                let current = self.reader.as_ref().map(|r| (r.page_index, r.total_pages));
                let opts = self.current_comic_image_options();
                self.pipeline.reconfigure_with_options(
                    self.core.surface_geom,
                    self.core.prefs.fit,
                    self.core.prefs.dither,
                    self.core.prefs.dark_mode,
                    opts,
                    current,
                );
                self.refresh_current_reader_page();
                self.sync_page_load_timer(ctx);
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            BiliAction::ToggleDownloadPause(task_id) => {
                if let Some(paused) = self.core.toggle_download_pause(&task_id)
                    && self.backend.is_online_capable()
                {
                    let _ = self.backend.send(BackendCommand::ToggleDownloadPause {
                        task_id,
                        pause: paused,
                    });
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::CancelDownload(task_id) => {
                self.core.cancel_download(&task_id);
                if self.backend.is_online_capable() {
                    let _ = self.backend.send(BackendCommand::CancelDownload { task_id });
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::DownloadsPage(delta) => {
                self.downloads_page = (self.downloads_page as i32 + delta).max(1) as usize;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            BiliAction::RefreshQr => {
                if self.backend.is_online_capable() {
                    self.core.qr_revision = self.core.qr_revision.saturating_add(1);
                    self.core.qr_status = i18n::text("eink_qr_loading_status");
                    let _ = self.backend.send(BackendCommand::StartQrLogin);
                } else {
                    self.core.refresh_offline_qr_preview();
                    self.qr_image =
                        render_qr_image(&self.core.qr_payload, 5, 2, next_image_generation()).ok();
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::RefreshSession => {
                if self.backend.is_online_capable() && self.core.signed_in {
                    let _ = self.backend.send(BackendCommand::RefreshSession);
                    self.show_toast(i18n::text("eink_session_refreshing"), ctx);
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::LoadWallet => {
                if self.backend.is_online_capable() && self.core.signed_in {
                    let _ = self.backend.send(BackendCommand::LoadWallet);
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SyncShelf => {
                self.sort_popover_open = false;
                if self.backend.is_online_capable() {
                    let _ = self.backend.send(BackendCommand::SyncShelf);
                    self.show_toast(i18n::text("common_syncing"), ctx);
                } else {
                    self.show_toast(i18n::text("acct_refreshed"), ctx);
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SignOut => {
                self.show_logout_dialog = false;
                let _ = self.backend.send(BackendCommand::SignOut);
                self.core.signed_in = false;
                self.core.wallet_summary = None;
                self.core.account_name = i18n::text("eink_acct_guest");
                self.show_toast(i18n::text("common_signed_out"), ctx);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleSleepCover => {
                self.core.prefs.sleep_cover_enabled = !self.core.prefs.sleep_cover_enabled;
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleTapCoverOpenReader => {
                self.core.prefs.tap_cover_open_reader = !self.core.prefs.tap_cover_open_reader;
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ClearImageCache => {
                self.pipeline.clear_all();
                self.core.clear_persisted_cache();
                self.show_toast(i18n::text("eink_acct_cache_cleared"), ctx);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::WarmVisibleCovers => {
                self.core.finish_deferred_startup();
                if self.prewarm_shelf_covers() > 0 {
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            BiliAction::FlushReadingProgress => {
                self.flush_reading_progress();
            }
            BiliAction::EnterSleepCover => {
                self.flush_reading_progress();
                ctx.cancel_timer(PAGE_LOAD_POLL_TIMER_ID);
                self.sort_popover_open = false;
                if self.screen != Screen::Sleep {
                    self.return_screen = self.screen;
                }
                self.screen = Screen::Sleep;
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            BiliAction::ExitSleepCover => {
                if self.screen == Screen::Sleep {
                    self.screen = self.return_screen;
                }
                self.refresh_status_snapshot();
                self.sync_page_load_timer(ctx);
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            BiliAction::SyncGeometry(geom) => {
                self.sync_surface_geometry(geom);
                self.sync_page_load_timer(ctx);
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            BiliAction::PollPendingPage => {
                if self.screen != Screen::Reader || self.pending_reader_page.is_none() {
                    ctx.cancel_timer(PAGE_LOAD_POLL_TIMER_ID);
                    return;
                }
                self.refresh_current_reader_page_with_wait(Duration::ZERO);
                if self.pending_reader_page.is_none() {
                    ctx.cancel_timer(PAGE_LOAD_POLL_TIMER_ID);
                    ctx.request_refresh(RefreshIntent::PageTurn { swipe: None });
                } else {
                    self.pending_poll_attempts = self.pending_poll_attempts.saturating_add(1);
                    self.sync_page_load_timer(ctx);
                }
            }
            BiliAction::Backend(event) => {
                self.handle_backend_event(event, ctx);
            }
            BiliAction::DismissToast => {
                self.toast_message = None;
                ctx.cancel_timer(TOAST_TIMER_ID);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::Quit => {
                self.flush_reading_progress();
                ctx.cancel_timer(TOAST_TIMER_ID);
                ctx.cancel_timer(PAGE_LOAD_POLL_TIMER_ID);
                ctx.quit();
            }
            BiliAction::Noop => {}
        }
    }

    fn view(&self, ui: &mut Ui<'_, BiliAction>) {
        match self.screen {
            Screen::Shelf => self.render_shelf(ui),
            Screen::Explore => self.render_explore(ui),
            Screen::Rank => self.render_rank(ui),
            Screen::Search => self.render_search(ui),
            Screen::Detail => self.render_detail(ui),
            Screen::Reader => self.render_reader(ui),
            Screen::Downloads => self.render_downloads(ui),
            Screen::QrLogin => self.render_qr_login(ui),
            Screen::Settings => self.render_settings(ui),
            Screen::Sleep => self.render_sleep(ui),
        }
    }

    fn on_gesture(&mut self, gesture: Gesture, ctx: &mut AppContext<BiliAction>) {
        if self.screen == Screen::Shelf
            && (self.sort_popover_open
                || self.shelf_filter_overflow_open
                || self.shelf_jump_open)
        {
            self.sort_popover_open = false;
            self.shelf_filter_overflow_open = false;
            self.shelf_jump_open = false;
            ctx.request_refresh(RefreshIntent::UiNormal);
            return;
        }
        if self.screen == Screen::Shelf {
            if let Gesture::Swipe { direction, .. } = gesture {
                match direction {
                    kindle_hw::refresh::SwipeDirection::Left => {
                        ctx.dispatch(BiliAction::ShelfPage(1));
                    }
                    kindle_hw::refresh::SwipeDirection::Right => {
                        ctx.dispatch(BiliAction::ShelfPage(-1));
                    }
                    _ => {}
                }
            }
            return;
        }
        if self.screen == Screen::Sleep && matches!(gesture, Gesture::Tap { .. }) {
            self.screen = self.return_screen;
            self.refresh_status_snapshot();
            ctx.request_refresh(RefreshIntent::CleanFlash);
            return;
        }
        if self.screen != Screen::Reader {
            return;
        }
        let logical_w = ctx.theme().logical_width as f32;
        let logical_h = ctx.theme().logical_height as f32;

        if self.unified_reader.lightbox().is_some() {
            if let Some(ra) = self.unified_reader.map_gesture(
                gesture,
                logical_w,
                logical_h,
                self.current_scene.as_ref(),
            ) {
                self.apply_reader_action(ra, ctx);
            }
            return;
        }

        if self.unified_reader.is_any_menu_open() {
            if matches!(gesture, Gesture::Tap { .. }) {
                self.unified_reader.set_chrome_visible(false);
                self.sync_overlay_from_unified_reader();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            return;
        }

        let action = self.reader_ctrl.handle_gesture(gesture, logical_w, logical_h);
        self.apply_comic_action(action, ctx);
    }
}

impl BiliEinkApp {
    fn handle_backend_event(&mut self, event: BackendEvent, ctx: &mut AppContext<BiliAction>) {
        match event {
            BackendEvent::QrChallengeReady { url, key } => {
                self.core.qr_payload = url;
                self.core.qr_key = Some(key);
                self.core.qr_status = i18n::text("eink_qr_ready_status");
                self.qr_image =
                    render_qr_image(&self.core.qr_payload, 5, 2, next_image_generation()).ok();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::QrScanned => {
                self.core.qr_status = i18n::text("eink_qr_scanned_status");
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::QrExpired => {
                self.core.qr_key = None;
                self.core.qr_status = i18n::text("eink_qr_expired_status");
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::QrError(code) => {
                self.core.qr_key = None;
                self.core.qr_status = i18n::format("eink_qr_error_status", &[("code", code)]);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::SignedIn {
                account_key,
                account_name,
            } => {
                self.core.signed_in = true;
                self.core.account_id = account_key;
                if !account_name.is_empty() {
                    self.core.account_name = account_name;
                }
                self.core.qr_key = None;
                self.core.qr_status = i18n::text("eink_qr_confirmed_status");
                if self.backend.is_online_capable() {
                    let _ = self.backend.send(BackendCommand::LoadWallet);
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::SessionRefreshed { account_name } => {
                if !account_name.is_empty() {
                    self.core.account_name = account_name;
                }
                self.show_toast(i18n::text("eink_session_refreshed"), ctx);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::SignedOut => {
                self.core.signed_in = false;
                self.core.wallet_summary = None;
                self.core.pending_unlock_quote = None;
                self.core.account_name = i18n::text("eink_acct_guest");
                self.core.qr_status = i18n::text("eink_qr_ready_status");
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::ShelfSynced { comics } => {
                self.core.apply_synced_comics(comics);
                if self.selected_comic_id.is_none() {
                    self.selected_comic_id = self.core.comics.first().map(|c| c.id.clone());
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::ExploreLoaded { tab, comics } => {
                self.core.online_explore_by_tab.insert(tab, comics.clone());
                if tab == self.explore_tab || self.core.online_explore.is_empty() {
                    self.core.online_explore = comics;
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::SearchResults { query, comics } => {
                self.core.online_search = Some((query, comics));
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::DetailLoaded { detail } => {
                let comic_id = detail.comic.id.clone();
                let placeholder_ep = format!("{comic_id}-ep1");
                let waiting_in_reader = self.screen == Screen::Reader
                    && self
                        .reader
                        .as_ref()
                        .is_some_and(|s| s.comic_id == comic_id && s.episode_id == placeholder_ep);
                self.core.apply_detail(detail);
                if waiting_in_reader {
                    self.open_reader_session(&comic_id, None);
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::EpisodeIndexReady {
                episode_id,
                total_pages,
                page_dims,
                ..
            } => {
                if let Some(session) = self.reader.as_mut()
                    && session.episode_id == episode_id
                {
                    session.total_pages = total_pages.max(1);
                    if session.page_paths.len() < session.total_pages {
                        session.page_paths.resize(session.total_pages, None);
                    }
                    session.page_dims = page_dims;
                    if session.page_dims.len() < session.total_pages {
                        session.page_dims.resize(session.total_pages, (0, 0));
                    }
                    let (cw, ch) = self.core.surface_geom.canvas_size();
                    let dims = session.resolved_page_dims((cw, ch));
                    self.reader_ctrl.set_pages(&dims);
                    self.reader_ctrl.set_page_index(session.page_index);
                }
            }
            BackendEvent::OnlinePageReady {
                episode_id,
                page_index,
                path,
                total_pages,
            } => {
                let mut needs_refresh = false;
                if let Some(session) = self.reader.as_mut()
                    && session.episode_id == episode_id
                {
                    session.total_pages = total_pages.max(session.total_pages);
                    if session.page_paths.len() <= page_index {
                        session.page_paths.resize(page_index + 1, None);
                    }
                    session.page_paths[page_index] = Some(path.clone());
                    if session.page_dims.len() < session.total_pages {
                        session.page_dims.resize(session.total_pages, (0, 0));
                    }
                    if session.page_dims.get(page_index).copied() == Some((0, 0))
                        && let Ok((w, h)) = kindle_imaging::probe_image_dimensions_file(&path)
                        && w > 0
                        && h > 0
                    {
                        session.page_dims[page_index] = (w, h);
                        let (cw, ch) = self.core.surface_geom.canvas_size();
                        let dims = session.resolved_page_dims((cw, ch));
                        self.reader_ctrl.set_pages(&dims);
                        self.reader_ctrl.set_page_index(session.page_index);
                    }
                    self.pipeline.register_online_page(
                        &episode_id,
                        page_index,
                        path,
                        session.page_index,
                        session.total_pages,
                    );
                    if session.page_index == page_index {
                        needs_refresh = true;
                    }
                }
                if needs_refresh {
                    self.refresh_current_reader_page();
                    self.sync_page_load_timer(ctx);
                    if self.pending_reader_page.is_none() {
                        ctx.request_refresh(RefreshIntent::PageTurn { swipe: None });
                    }
                }
            }
            BackendEvent::CoverDownloaded { comic_id, path } => {
                self.core.cover_paths.insert(comic_id.clone(), path.clone());
                let _ = self.pipeline.load_or_get_cover(&comic_id, &path);
                match self.screen {
                    Screen::Shelf => {
                        if self.is_comic_visible_on_current_shelf_page(&comic_id) {
                            ctx.schedule_timer(
                                COVER_REFRESH_TIMER_ID,
                                std::time::Duration::from_millis(80),
                                BiliAction::FlushCoverRefresh,
                            );
                        }
                    }
                    Screen::Detail => {
                        if self.selected_comic_id.as_deref() == Some(comic_id.as_str()) {
                            ctx.request_refresh(RefreshIntent::UiNormal);
                        }
                    }
                    Screen::Explore | Screen::Rank | Screen::Search | Screen::Sleep => {
                        ctx.request_refresh(RefreshIntent::UiNormal);
                    }
                    _ => {}
                }
            }
            BackendEvent::DownloadUpdated { record } => {
                self.core.persist_download(record);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::WalletLoaded { summary } => {
                self.core.wallet_summary = Some(summary);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::UnlockQuoteReady {
                comic_id,
                episode_id,
                pay_gold,
                wallet_summary,
            } => {
                if let Some(summary) = &wallet_summary {
                    self.core.wallet_summary = Some(summary.clone());
                }
                let price_str = pay_gold
                    .map(|g| {
                        i18n::format("eink_reader_gold_price", &[("gold", format!("{g:.0}"))])
                    })
                    .unwrap_or_else(|| i18n::text("eink_reader_unlock_price_default"));
                let wallet_part = wallet_summary
                    .as_deref()
                    .map(|w| format!(" ({w})"))
                    .unwrap_or_default();
                self.core.pending_unlock_quote = Some(UnlockQuoteState {
                    comic_id,
                    episode_id,
                    pay_gold,
                    wallet_summary,
                });
                self.show_toast(
                    i18n::format(
                        "eink_reader_unlock_quote_toast",
                        &[("price", price_str), ("wallet", wallet_part)],
                    ),
                    ctx,
                );
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::EpisodeUnlocked {
                comic_id,
                episode_id,
            } => {
                self.core.pending_unlock_quote = None;
                self.show_toast(i18n::text("eink_reader_unlock_success"), ctx);
                if self.backend.is_online_capable() {
                    let _ = self.backend.send(BackendCommand::LoadDetail {
                        comic_id: comic_id.clone(),
                    });
                    let _ = self.backend.send(BackendCommand::FetchEpisodePages {
                        comic_id,
                        episode_id,
                        start_page: 0,
                    });
                    let _ = self.backend.send(BackendCommand::LoadWallet);
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::ToastError(code) => {
                self.show_toast(code, ctx);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
        }
    }
}

fn progress_subtitle(comic: &Comic) -> String {
    if comic.finished && comic.progress >= 100 {
        i18n::text("eink_badge_done")
    } else if comic.progress > 0 {
        format!("{}%", comic.progress)
    } else {
        i18n::text("eink_badge_unread")
    }
}

fn tap_zone_label_for(preset: TapZonePreset, strings: &kindle_app_shell::ShellStrings) -> String {
    let tz = &strings.tap_zone;
    match preset {
        TapZonePreset::StandardThreeZone => tz.std_three.clone(),
        TapZonePreset::AsymmetricRightHanded => tz.right_asym.clone(),
        TapZonePreset::FullScreenAdvance => tz.full_next.clone(),
        TapZonePreset::LShaped => tz.l_shaped.clone(),
        TapZonePreset::SwipeOnly => tz.swipe_only.clone(),
    }
}
