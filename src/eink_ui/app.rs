//! Complete zero-Slint `EinkApp` implementation for BiliComics on Kindle Scribe
//! (KSC, 930x1240 / 1860x2480) and Kindle Paperwhite 6 (KPW6, 632x840 / 1272x1696).
//!
//! Powered by `kindle-comic-kit` (`ComicReaderController`, `ComicPrefetchPipeline`,
//! `CoverThumbStore`), `kindle-eink-ui` (`AppContext` live dark mode, frontlight,
//! refresh policy, timers), `crate::i18n` Simplified Chinese localization, and
//! `BackendWorkerHandle` for non-blocking BiliComics online API & downloads.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kindle_comic_kit::{
    ComicAction, ComicReaderController, PreparedComicPage, ReaderTurnIntent, ReadingMode,
    SpreadOptions,
};
use kindle_eink_ui::{
    AdmissionPolicy, Align, AppContext, AppProxy, BoxStyle, Edges, EinkApp, Gesture, Gray,
    GrayImageRef, IconId, ImageFit, Justify, KeyboardAction, LayoutStyle, NodeId, PopoverItem,
    PressStyle, RefreshIntent, Size, SurfaceClass, SurfaceGeometry, TextAlign, TextInputState,
    TextStyle, Ui, action_button, bottom_nav, cover_card, empty_state, filter_chip, icon_button,
    page_bar, page_header, popover_menu, reader_toolbar, segmented_control, sleep_screen, slider,
    tab_strip, text_input, toast, toggle_row, touch_keyboard,
};
use kindle_hw::frontlight::FRONTLIGHT_MAX_LEVEL;
use kindle_hw::refresh_policy::RefreshPreset;
use kindle_ime::ImeController;
use kindle_reader_kit::{
    ComicControlState, ComicDirection, ComicLayoutMode, ControlProfile, ImageLightboxState,
    NavigationRequest, PageScene, ReaderAction, ReaderController, ReaderExtensionSlot,
    ReaderPanelTab, SlotPlacement, TocItem, render_reader_view,
};

use crate::domain::{Comic, EpisodeAccess};
use crate::eink_ui::backend_worker::{BackendCommand, BackendEvent, BackendWorkerHandle};
use crate::eink_ui::imaging::{
    ComicImageOptions, MangaImagePipeline, next_image_generation, render_qr_image,
    synthetic_manga_page,
};
use crate::eink_ui::state::{
    AppConfig, CoreState, ExploreTab, ReaderOverlay, ReaderSession, Screen, ShelfFilter, ShelfSort,
    UnlockQuoteState,
};
use crate::i18n;
use crate::input::bundled_dictionary_in;
use crate::reader::{FitMode, PageDirection, SpatialDither};
use crate::store::DownloadStatus;

const TOAST_TIMER_ID: u64 = 100;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchFieldTarget {
    Catalog,
}

/// All user, backend, and lifecycle actions handled by [`BiliEinkApp`].
#[derive(Clone, Debug, PartialEq)]
pub enum BiliAction {
    Navigate(Screen),
    SetShelfFilter(ShelfFilter),
    ToggleSortPopover,
    SetShelfSort(ShelfSort),
    ShelfPage(i32),
    SetExploreTab(ExploreTab),
    ExplorePage(i32),
    FocusSearch,
    ClearSearch,
    ImeKey(KeyboardAction),
    OpenDetail(String),
    DetailEpisodePage(i32),
    ToggleFavorite(String),
    DownloadComic(String),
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
    SetZoom(u16),
    SetBrightness(u8),
    SetWarmth(u8),
    SetFrontlightPreset(u8, u8),
    SetRefreshPreset(RefreshPreset),
    SetFullRefreshEvery(u32),
    ManualCleanFlash,
    ToggleDarkMode,
    ToggleDownloadPause(String),
    CancelDownload(String),
    DownloadsPage(i32),
    RefreshQr,
    RefreshSession,
    LoadWallet,
    SyncShelf,
    SignOut,
    ToggleSleepCover,
    ClearImageCache,
    WarmVisibleCovers,
    FlushReadingProgress,
    EnterSleepCover,
    ExitSleepCover,
    SyncGeometry(SurfaceGeometry),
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
    pub shelf_filter: ShelfFilter,
    pub shelf_sort: ShelfSort,
    pub sort_popover_open: bool,
    pub shelf_page: usize,
    pub explore_tab: ExploreTab,
    pub explore_page: usize,
    pub search_input: TextInputState,
    pub ime: ImeController<SearchFieldTarget>,
    pub selected_comic_id: Option<String>,
    pub detail_episode_page: usize,
    pub reader: Option<ReaderSession>,
    pub current_page_image: Option<GrayImageRef>,
    pub current_scene: Option<PageScene>,
    pub current_prepared: Option<Arc<PreparedComicPage>>,
    pub last_turn_was_warm: bool,
    pub reader_chrome_visible: bool,
    pub reader_overlay: ReaderOverlay,
    pub reader_episode_page: usize,
    pub downloads_page: usize,
    pub qr_image: Option<GrayImageRef>,
    pub anchor_dirty: bool,
    pub toast_message: Option<String>,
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
        let search_input = TextInputState::new(i18n::text("eink_search_placeholder"))
            .with_policy(AdmissionPolicy::search_query(64, 32));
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
        let reader_ctrl = ComicReaderController::new(core.prefs.reading_mode, log_w, log_h);
        let unified_reader = Self::build_unified_reader("", "", &core);
        let backend = BackendWorkerHandle::new(data_dir, offline);

        let mut app = Self {
            core,
            pipeline,
            backend,
            reader_ctrl,
            unified_reader,
            screen: Screen::Shelf,
            return_screen: Screen::Shelf,
            shelf_filter: ShelfFilter::All,
            shelf_sort: ShelfSort::Recent,
            sort_popover_open: false,
            shelf_page: 1,
            explore_tab: ExploreTab::All,
            explore_page: 1,
            search_input,
            ime: ImeController::new(),
            selected_comic_id,
            detail_episode_page: 1,
            reader: None,
            current_page_image: None,
            current_scene: None,
            current_prepared: None,
            last_turn_was_warm: false,
            reader_chrome_visible: false,
            reader_overlay: ReaderOverlay::None,
            reader_episode_page: 1,
            downloads_page: 1,
            qr_image: None,
            anchor_dirty: false,
            toast_message: None,
        };

        // On Frame #1 only check bounded CoverThumbStore cache without blocking on PNG decode.
        app.prewarm_cached_shelf_covers();
        app.apply_initial_screen(initial_screen);
        app
    }

    fn comic_control_from_prefs(core: &CoreState) -> ComicControlState {
        let (layout_mode, direction) = match core.prefs.reading_mode {
            ReadingMode::DoubleSpread => (
                ComicLayoutMode::DoubleSpread,
                match core.prefs.direction {
                    PageDirection::RightToLeft => ComicDirection::Rtl,
                    PageDirection::LeftToRight => ComicDirection::Ltr,
                },
            ),
            ReadingMode::VerticalStrip => (ComicLayoutMode::VerticalStrip, ComicDirection::Vertical),
            ReadingMode::PanelSplit => (
                ComicLayoutMode::PanelSplit,
                match core.prefs.direction {
                    PageDirection::RightToLeft => ComicDirection::Rtl,
                    PageDirection::LeftToRight => ComicDirection::Ltr,
                },
            ),
            ReadingMode::LeftToRight => (ComicLayoutMode::Single, ComicDirection::Ltr),
            ReadingMode::RightToLeft => (ComicLayoutMode::Single, ComicDirection::Rtl),
        };
        ComicControlState {
            layout_mode,
            direction,
            smart_crop: core.prefs.smart_crop,
            contrast: core.prefs.contrast,
            gamma: core.prefs.gamma,
            sharpen: core.prefs.sharpen,
            dither: core.prefs.dither.to_imaging(),
            zoom: 1.0,
        }
    }

    fn build_unified_reader(book_id: &str, title: &str, core: &CoreState) -> ReaderController {
        let mut ctrl = ReaderController::new(
            book_id,
            title,
            ControlProfile::Comic(Self::comic_control_from_prefs(core)),
            Instant::now(),
        );
        ctrl.panel.display.dark_mode = core.prefs.dark_mode;
        ctrl.panel.display.frontlight_brightness = core.frontlight.brightness();
        ctrl.panel.display.frontlight_warmth = core.frontlight.warmth();
        ctrl.panel.display.supports_warmth = core.frontlight.capabilities().warmth;
        ctrl.panel.display.refresh_preset = core.prefs.refresh_preset;
        ctrl.panel.display.full_refresh_every = core.prefs.full_refresh_every;
        ctrl.panel.display.rotation = core.surface_geom.rotation;
        ctrl.panel.extensions = vec![
            ReaderExtensionSlot::new("unlock", i18n::text("eink_ext_unlock"))
                .with_placement(SlotPlacement::Panel),
            ReaderExtensionSlot::new("download", i18n::text("eink_ext_download"))
                .with_placement(SlotPlacement::TopBar),
        ];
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
        self.unified_reader.panel.profile =
            ControlProfile::Comic(Self::comic_control_from_prefs(&self.core));
        if let ControlProfile::Comic(comic) = &mut self.unified_reader.panel.profile {
            comic.set_zoom(self.reader_ctrl.zoom_pan.zoom);
        }
        self.unified_reader.panel.display.dark_mode = self.core.prefs.dark_mode;
        self.unified_reader.panel.display.frontlight_brightness = self.core.frontlight.brightness();
        self.unified_reader.panel.display.frontlight_warmth = self.core.frontlight.warmth();
        self.unified_reader.panel.display.supports_warmth =
            self.core.frontlight.capabilities().warmth;
        self.unified_reader.panel.display.refresh_preset = self.core.prefs.refresh_preset;
        self.unified_reader.panel.display.full_refresh_every = self.core.prefs.full_refresh_every;
        self.unified_reader.panel.display.rotation = self.core.surface_geom.rotation;
    }

    /// Table of contents items for the unified `kindle_reader_kit` TOC tab.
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
                let meta = match ep.access {
                    EpisodeAccess::Locked => {
                        if let Some(gold) = ep.pay_gold {
                            i18n::format(
                                "eink_reader_gold_price",
                                &[("gold", format!("{gold:.0}"))],
                            )
                        } else {
                            i18n::text("eink_reader_locked")
                        }
                    }
                    _ if idx == session.episode_index => i18n::text("eink_detail_ep_current"),
                    _ if ep.read => i18n::text("eink_detail_ep_read"),
                    _ => format!("#{}", ep.short_title),
                };
                TocItem::new(idx, title).with_meta(meta)
            })
            .collect()
    }

    /// Build the active [`PageScene::FullBleedRaster`] for unified reader rendering.
    pub fn current_page_scene(&self) -> PageScene {
        if let Some(scene) = &self.current_scene {
            return scene.clone();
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
        render_reader_view(ui, &self.unified_reader, &scene, &toc)
    }

    /// Attach the live `EventLoopCore` `AppProxy` so the background Tokio actor
    /// can push online QR, catalog, decrypted page, and download updates directly
    /// into the UI event loop via `WakePipe`.
    pub fn attach_proxy(&mut self, proxy: AppProxy<BiliAction>) {
        self.backend.attach_proxy(proxy);
        if self.backend.is_online_capable() {
            let _ = self.backend.send(BackendCommand::SyncShelf);
        }
    }

    fn apply_initial_screen(&mut self, target: Screen) {
        match target {
            Screen::Shelf => self.screen = Screen::Shelf,
            Screen::Explore => self.screen = Screen::Explore,
            Screen::Search => {
                self.screen = Screen::Search;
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
            Screen::Account => {
                self.ensure_qr_ready();
                self.screen = Screen::Account;
            }
            Screen::Sleep => self.screen = Screen::Sleep,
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
            self.unified_reader.panel.display.rotation = geom.rotation;
            self.refresh_current_reader_page();
        }
    }

    /// Load only already-cached `.g8` thumbnails via `CoverThumbStore` without PNG decoding.
    pub fn prewarm_cached_shelf_covers(&mut self) {
        let ids: Vec<String> = self
            .core
            .comics
            .iter()
            .take(8)
            .map(|c| c.id.clone())
            .collect();
        for id in ids {
            let _ = self.pipeline.load_cached_cover_only(&id);
        }
    }

    pub fn prewarm_shelf_covers(&mut self) -> usize {
        let before = self.pipeline.cached_cover_count();
        let ids: Vec<String> = self
            .core
            .comics
            .iter()
            .take(8)
            .map(|c| c.id.clone())
            .collect();
        for id in ids {
            if let Some(path) = self.core.cover_paths.get(&id).cloned() {
                let _ = self.pipeline.load_or_get_cover(&id, &path);
            }
        }
        self.pipeline.cached_cover_count().saturating_sub(before)
    }

    fn cover_for(&self, comic_id: &str) -> Option<GrayImageRef> {
        self.pipeline.get_cover(comic_id)
    }

    fn ensure_cover_loaded(&mut self, comic_id: &str) {
        if self.pipeline.get_cover(comic_id).is_some() {
            return;
        }
        if let Some(path) = self.core.cover_paths.get(comic_id).cloned() {
            let _ = self.pipeline.load_or_get_cover(comic_id, &path);
        }
    }

    pub fn open_reader_session(&mut self, comic_id: &str, episode_index: Option<usize>) {
        if let Some(session) = self.core.build_reader_session(comic_id, episode_index) {
            self.selected_comic_id = Some(comic_id.to_owned());
            let (cw, ch) = self.core.surface_geom.canvas_size();
            let dims: Vec<(u32, u32)> = vec![(cw, ch); session.total_pages];
            let spread_opts = SpreadOptions {
                cover_alone: true,
                rtl: self.core.prefs.direction == PageDirection::RightToLeft,
                wide_aspect_threshold: 1.15,
            };
            self.reader_ctrl.set_mode(self.core.prefs.reading_mode);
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

            // If online and this episode has uncached pages, kick off batched decryption/fetch.
            if self.backend.is_online_capable()
                && session.page_paths.get(session.page_index).is_none_or(Option::is_none)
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

    fn set_current_raster_page(&mut self, img: GrayImageRef, prepared: Option<Arc<PreparedComicPage>>) {
        self.current_scene = Some(PageScene::FullBleedRaster(img.clone()));
        self.current_page_image = Some(img);
        self.current_prepared = prepared;
    }

    fn refresh_current_reader_page(&mut self) {
        let Some(session) = self.reader.as_ref() else {
            return;
        };
        let page_idx = session.page_index;
        let total = session.total_pages;

        // Mode-aware rendering backed by `ComicPrefetchPipeline`,
        // `VerticalStripCompositor`, `DoubleSpreadComposer`, and `ComicReaderController`.
        if self.reader_ctrl.mode() == ReadingMode::DoubleSpread
            && let Some(spread) = self.reader_ctrl.current_spread()
        {
            self.last_turn_was_warm = self.pipeline.is_page_warm(page_idx);
            let img = self.pipeline.render_double_spread(spread, total);
            self.set_current_raster_page(img, None);
            self.sync_unified_reader_from_session();
            return;
        }

        if self.reader_ctrl.mode() == ReadingMode::VerticalStrip {
            self.last_turn_was_warm = self.pipeline.is_page_warm(page_idx);
            if let Some((sliced, total_strip_h)) =
                self.pipeline
                    .render_vertical_slice(page_idx, &self.reader_ctrl.vertical, total)
            {
                if self.reader_ctrl.vertical.total_scaled_height != total_strip_h {
                    self.reader_ctrl
                        .vertical
                        .reset_for_strip(total_strip_h, false);
                }
                self.set_current_raster_page(sliced, None);
                self.sync_unified_reader_from_session();
                return;
            }
        }

        let (base_img, prepared, was_warm) = self.pipeline.acquire_page(page_idx, total);
        self.last_turn_was_warm = was_warm;

        if let Some(prep) = prepared.as_ref() {
            if self.reader_ctrl.mode() == ReadingMode::PanelSplit
                && let Some(gray) = prep.canonical_gray.as_deref()
            {
                let rtl = self.core.prefs.direction == PageDirection::RightToLeft;
                self.reader_ctrl.panels.load_from_gray(
                    gray,
                    prep.display_width,
                    prep.display_height,
                    rtl,
                    false,
                );
                if let Some(panel_box) = self.reader_ctrl.current_panel()
                    && let Some(panel_img) = self.pipeline.render_panel_box(prep, panel_box)
                {
                    self.set_current_raster_page(panel_img, prepared);
                    self.sync_unified_reader_from_session();
                    return;
                }
            } else if self.reader_ctrl.zoom_pan.is_zoomed()
                && let Some(zoomed) = self
                    .pipeline
                    .render_zoomed_page(prep, &self.reader_ctrl.zoom_pan)
            {
                self.set_current_raster_page(zoomed, prepared);
                self.sync_unified_reader_from_session();
                return;
            }
        }

        self.set_current_raster_page(base_img, prepared);
        self.sync_unified_reader_from_session();
    }

    fn apply_comic_action(&mut self, action: ComicAction, ctx: &mut AppContext<BiliAction>) {
        match action {
            ComicAction::None => {}
            ComicAction::ToggleMenu => {
                let next = !self.unified_reader.chrome_visible();
                self.unified_reader.set_chrome_visible(next);
                self.reader_chrome_visible = next;
                if !next {
                    self.reader_overlay = ReaderOverlay::None;
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            ComicAction::PageChanged { page_index, intent } => {
                if let Some(session) = self.reader.as_mut() {
                    session.page_index = page_index;
                    if self.backend.is_online_capable()
                        && session.page_paths.get(page_index).is_none_or(Option::is_none)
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
                self.anchor_dirty = true;
                ctx.request_refresh(intent);
            }
            ComicAction::SpreadChanged { spread, intent, .. } => {
                let primary = spread.primary_page();
                if let Some(session) = self.reader.as_mut() {
                    session.page_index = primary;
                }
                self.toast_message = None;
                self.refresh_current_reader_page();
                self.anchor_dirty = true;
                ctx.request_refresh(intent);
            }
            ComicAction::VerticalScrolled {
                page_index, intent, ..
            } => {
                let total = self.reader.as_ref().map_or(1, |r| r.total_pages);
                if let Some(session) = self.reader.as_mut() {
                    session.page_index = page_index;
                }
                if let Some((sliced, total_strip_h)) =
                    self.pipeline
                        .render_vertical_slice(page_index, &self.reader_ctrl.vertical, total)
                {
                    self.reader_ctrl.vertical.total_scaled_height = total_strip_h;
                    self.set_current_raster_page(sliced, None);
                    self.sync_unified_reader_from_session();
                } else {
                    self.refresh_current_reader_page();
                }
                self.anchor_dirty = true;
                ctx.request_refresh(intent);
            }
            ComicAction::PanelChanged {
                panel_box, intent, ..
            } => {
                if let Some(prep) = self.current_prepared.as_ref().cloned()
                    && let Some(panel_img) = self.pipeline.render_panel_box(&prep, panel_box)
                {
                    self.set_current_raster_page(panel_img, Some(prep));
                }
                ctx.request_refresh(intent);
            }
            ComicAction::Panned { intent } => {
                if let Some(prep) = self.current_prepared.as_ref().cloned() {
                    if self.reader_ctrl.zoom_pan.is_zoomed() {
                        if let Some(zoomed) = self
                            .pipeline
                            .render_zoomed_page(&prep, &self.reader_ctrl.zoom_pan)
                        {
                            self.set_current_raster_page(zoomed, Some(prep));
                        }
                    } else {
                        self.refresh_current_reader_page();
                    }
                }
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
                    ctx.request_refresh(RefreshIntent::PageTurn { swipe: None });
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
                    ctx.request_refresh(RefreshIntent::PageTurn { swipe: None });
                } else {
                    self.show_toast(i18n::text("eink_reader_first_page"), ctx);
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
        }
    }

    fn apply_reader_action(&mut self, action: ReaderAction, ctx: &mut AppContext<BiliAction>) {
        let prev_dark = self.unified_reader.panel.display.dark_mode;
        let prev_bright = self.unified_reader.panel.display.frontlight_brightness;
        let prev_warmth = self.unified_reader.panel.display.frontlight_warmth;
        let prev_preset = self.unified_reader.panel.display.refresh_preset;
        let prev_every = self.unified_reader.panel.display.full_refresh_every;
        let prev_page = self.unified_reader.page_index();

        let scene_snapshot = self.current_scene.clone();
        let res = self
            .unified_reader
            .apply_action(action.clone(), scene_snapshot.as_ref(), Instant::now());

        self.reader_chrome_visible = self.unified_reader.chrome_visible();
        self.reader_overlay = match self.unified_reader.panel.active_tab {
            ReaderPanelTab::None => ReaderOverlay::None,
            ReaderPanelTab::Toc => ReaderOverlay::Episodes,
            ReaderPanelTab::ModeSettings => ReaderOverlay::Settings,
            ReaderPanelTab::Display => ReaderOverlay::Frontlight,
            ReaderPanelTab::Bookmarks | ReaderPanelTab::Extensions => ReaderOverlay::Settings,
        };

        // Sync display settings changes back to CoreState + AppContext.
        let disp = self.unified_reader.panel.display;
        if disp.dark_mode != prev_dark {
            self.core.prefs.dark_mode = disp.dark_mode;
            ctx.set_dark_mode(disp.dark_mode);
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
        if disp.frontlight_brightness != prev_bright || disp.frontlight_warmth != prev_warmth {
            let cb = self.core.frontlight.set_brightness(disp.frontlight_brightness);
            let cw = self.core.frontlight.set_warmth(disp.frontlight_warmth);
            self.core.prefs.brightness = cb;
            self.core.prefs.warmth = cw;
            ctx.set_frontlight(Some(cb), Some(cw));
            self.core.save_preferences();
        }
        if disp.refresh_preset != prev_preset || disp.full_refresh_every != prev_every {
            self.core.prefs.refresh_preset = disp.refresh_preset;
            self.core.prefs.full_refresh_every = disp.full_refresh_every;
            ctx.set_refresh_policy(self.core.prefs.to_refresh_policy());
            self.core.save_preferences();
        }

        // Sync ControlProfile::Comic mutations back to CoreState, ComicReaderController, and Pipeline.
        if res.layout_invalidated
            && let ControlProfile::Comic(comic) = self.unified_reader.panel.profile.clone()
        {
            let new_mode = comic.to_comic_reading_mode();
            self.core.prefs.reading_mode = new_mode;
            self.core.prefs.direction = match comic.direction {
                ComicDirection::Ltr => PageDirection::LeftToRight,
                ComicDirection::Rtl | ComicDirection::Vertical => PageDirection::RightToLeft,
            };
            self.core.prefs.smart_crop = comic.smart_crop;
            self.core.prefs.contrast = comic.contrast;
            self.core.prefs.gamma = comic.gamma;
            self.core.prefs.sharpen = comic.sharpen;
            self.core.prefs.dither = SpatialDither::from_imaging(comic.dither);
            self.reader_ctrl.set_mode(new_mode);
            if let Some(session) = self.reader.as_ref() {
                let (cw, ch) = self.core.surface_geom.canvas_size();
                let dims = vec![(cw, ch); session.total_pages];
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

        if matches!(action, ReaderAction::ResetComicZoom | ReaderAction::LightboxResetZoom) {
            self.reader_ctrl.zoom_pan.reset();
            self.refresh_current_reader_page();
        }

        // Handle page changes initiated by ReaderController (PrevPage, NextPage, ScrubToPercent).
        if self.unified_reader.page_index() != prev_page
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
                    self.screen = Screen::Detail;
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

        // Handle app-specific ReaderExtensionSlot triggers ("unlock", "download").
        if let Some(ext_id) = res.extension_triggered {
            self.handle_reader_extension(&ext_id, ctx);
        }

        if res.flush_due.is_some() {
            self.flush_reading_progress();
        }

        ctx.request_refresh(res.refresh_intent);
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

    fn shelf_columns(&self, scribe: bool) -> usize {
        if scribe { 4 } else { 3 }
    }

    fn shelf_page_size(&self, scribe: bool) -> usize {
        self.shelf_columns(scribe) * 2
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
                format!("BiliComics · {}", i18n::text("sleep_neutral")),
                self.cover_for(&comic.id),
            );
        }
        (
            i18n::text("app_name"),
            i18n::text("sleep_neutral"),
            None,
        )
    }

    fn render_shelf(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let cols = self.shelf_columns(t.scribe);
        let page_size = self.shelf_page_size(t.scribe);
        let items = self
            .core
            .filtered_shelf_comics(self.shelf_filter, self.shelf_sort);
        let total_pages = items.len().div_ceil(page_size).max(1);
        let cur_page = self.shelf_page.clamp(1, total_pages);
        let start = (cur_page - 1) * page_size;
        let visible = &items[start..items.len().min(start + page_size)];

        let title = i18n::text("app_name");
        let lbl_all = i18n::text("eink_filter_all");
        let lbl_reading = i18n::text("eink_filter_reading");
        let lbl_saved = i18n::text("eink_filter_saved");
        let lbl_fav = i18n::text("eink_filter_fav");

        ui.zstack(LayoutStyle::fill(), |ui| {
            ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
                page_header(
                    ui,
                    &title,
                    Some((IconId::Sliders, BiliAction::ToggleSortPopover)),
                    Some((IconId::Search, BiliAction::Navigate(Screen::Search))),
                );

                ui.hstack(
                    LayoutStyle::fill_width()
                        .with_padding(Edges::vh(t.gap_sm, t.margin))
                        .with_gap(t.gap_sm)
                        .with_align(Align::Center),
                    |ui| {
                        filter_chip(
                            ui,
                            &lbl_all,
                            self.shelf_filter == ShelfFilter::All,
                            BiliAction::SetShelfFilter(ShelfFilter::All),
                        );
                        filter_chip(
                            ui,
                            &lbl_reading,
                            self.shelf_filter == ShelfFilter::Reading,
                            BiliAction::SetShelfFilter(ShelfFilter::Reading),
                        );
                        filter_chip(
                            ui,
                            &lbl_saved,
                            self.shelf_filter == ShelfFilter::Downloaded,
                            BiliAction::SetShelfFilter(ShelfFilter::Downloaded),
                        );
                        filter_chip(
                            ui,
                            &lbl_fav,
                            self.shelf_filter == ShelfFilter::Favorites,
                            BiliAction::SetShelfFilter(ShelfFilter::Favorites),
                        );
                    },
                );

                if visible.is_empty() {
                    let empty_t = i18n::text("eink_shelf_empty_title");
                    let empty_h = i18n::text("eink_shelf_empty_hint");
                    let show_all = i18n::text("eink_shelf_show_all");
                    empty_state(
                        ui,
                        IconId::Book,
                        &empty_t,
                        Some(&empty_h),
                        Some((&show_all, BiliAction::SetShelfFilter(ShelfFilter::All))),
                    );
                } else {
                    ui.grid(
                        cols as u16,
                        LayoutStyle::fill()
                            .with_padding(Edges::vh(t.gap_sm, t.margin))
                            .with_gap(t.gap_md),
                        |ui| {
                            for comic in visible {
                                let cover = self.cover_for(&comic.id);
                                let badge = progress_badge(
                                    comic,
                                    self.core.is_comic_downloaded(&comic.id),
                                );
                                let author = if comic.author.is_empty() {
                                    None
                                } else {
                                    Some(comic.author.as_str())
                                };
                                cover_card(
                                    ui,
                                    &comic.title,
                                    author,
                                    cover,
                                    Some(&badge),
                                    BiliAction::OpenDetail(comic.id.clone()),
                                );
                            }
                        },
                    );
                }

                page_bar(
                    ui,
                    cur_page,
                    total_pages,
                    (cur_page > 1).then_some(BiliAction::ShelfPage(-1)),
                    (cur_page < total_pages).then_some(BiliAction::ShelfPage(1)),
                );
                self.render_bottom_nav(ui, 0);
            });

            if self.sort_popover_open {
                let sort_title = i18n::text("eink_sort_title");
                let s_recent = i18n::text("eink_sort_recent");
                let s_name = i18n::text("eink_sort_name");
                let s_prog = i18n::text("eink_sort_progress");
                ui.vstack(
                    LayoutStyle::fill()
                        .with_padding(Edges::new(t.header_height + 6, t.margin, 0, t.margin))
                        .with_align(Align::Start),
                    |ui| {
                        popover_menu(
                            ui,
                            Some(&sort_title),
                            &[
                                PopoverItem::new(&s_recent, BiliAction::SetShelfSort(ShelfSort::Recent))
                                    .with_checked(self.shelf_sort == ShelfSort::Recent),
                                PopoverItem::new(&s_name, BiliAction::SetShelfSort(ShelfSort::Title))
                                    .with_checked(self.shelf_sort == ShelfSort::Title),
                                PopoverItem::new(
                                    &s_prog,
                                    BiliAction::SetShelfSort(ShelfSort::Progress),
                                )
                                .with_checked(self.shelf_sort == ShelfSort::Progress),
                            ],
                        );
                    },
                );
            }
        });
    }

    fn render_explore(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let cols = if t.scribe { 4 } else { 3 };
        let page_size = cols * 2;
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

        let hdr = i18n::text("eink_explore_title");
        let t_all = i18n::text("eink_explore_all");
        let t_hot = i18n::text("eink_explore_hot");
        let t_done = i18n::text("eink_explore_done");
        let t_new = i18n::text("eink_explore_new");

        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                &hdr,
                None,
                Some((IconId::Search, BiliAction::Navigate(Screen::Search))),
            );
            tab_strip(
                ui,
                &[
                    (&t_all, BiliAction::SetExploreTab(ExploreTab::All)),
                    (&t_hot, BiliAction::SetExploreTab(ExploreTab::Hot)),
                    (&t_done, BiliAction::SetExploreTab(ExploreTab::Completed)),
                    (&t_new, BiliAction::SetExploreTab(ExploreTab::New)),
                ],
                tab_idx,
            );
            if visible.is_empty() {
                let et = i18n::text("eink_explore_empty_title");
                let eh = i18n::text("eink_explore_empty_hint");
                empty_state(ui, IconId::Search, &et, Some(&eh), None);
            } else {
                ui.grid(
                    cols as u16,
                    LayoutStyle::fill()
                        .with_padding(Edges::vh(t.gap_sm, t.margin))
                        .with_gap(t.gap_md),
                    |ui| {
                        for comic in visible {
                            let genre = if comic.genre.is_empty() {
                                None
                            } else {
                                Some(comic.genre.as_str())
                            };
                            let chapters = i18n::format(
                                "eink_badge_ch",
                                &[("count", comic.chapter_count.to_string())],
                            );
                            cover_card(
                                ui,
                                &comic.title,
                                genre,
                                self.cover_for(&comic.id),
                                Some(&chapters),
                                BiliAction::OpenDetail(comic.id.clone()),
                            );
                        }
                    },
                );
            }
            page_bar(
                ui,
                cur_page,
                total_pages,
                (cur_page > 1).then_some(BiliAction::ExplorePage(-1)),
                (cur_page < total_pages).then_some(BiliAction::ExplorePage(1)),
            );
            self.render_bottom_nav(ui, 1);
        });
    }

    fn render_search(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let dict = bundled_dictionary_in(Some(&self.core.config.data_dir));
        let results = self.core.search_comics(self.search_input.text());
        let max_rows = if self.ime.is_open() {
            if t.scribe { 5 } else { 3 }
        } else if t.scribe {
            10
        } else {
            7
        };
        let hdr = i18n::text("eink_search_title");

        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                &hdr,
                Some((IconId::Back, BiliAction::Navigate(Screen::Shelf))),
                None,
            );
            ui.vstack(
                LayoutStyle::fill_width()
                    .with_padding(Edges::vh(t.gap_sm, t.margin))
                    .with_gap(t.gap_sm),
                |ui| {
                    let comp = (!self.ime.input.composition.is_empty())
                        .then_some(self.ime.input.composition.as_str());
                    text_input(
                        ui,
                        &self.search_input,
                        comp,
                        Some(IconId::Search),
                        BiliAction::FocusSearch,
                        Some(BiliAction::ClearSearch),
                    );
                },
            );

            ui.vstack(LayoutStyle::fill(), |ui| {
                if results.is_empty() {
                    let et = i18n::text("eink_search_empty_title");
                    let eh = i18n::text("eink_search_empty_hint");
                    let clr = i18n::text("eink_search_clear");
                    empty_state(
                        ui,
                        IconId::Search,
                        &et,
                        Some(&eh),
                        Some((&clr, BiliAction::ClearSearch)),
                    );
                } else {
                    let row_h = t.row_height.max(t.touch);
                    for comic in results.iter().take(max_rows) {
                        let row = ui.panel(
                            LayoutStyle::fill_width()
                                .with_height(Size::Fixed(row_h))
                                .with_padding(Edges::vh(0, t.margin)),
                            BoxStyle::bordered(
                                Some(t.palette.paper),
                                t.palette.weak_line,
                                t.rule_width,
                            ),
                            |ui| {
                                ui.hstack(
                                    LayoutStyle::fill()
                                        .with_align(Align::Center)
                                        .with_justify(Justify::SpaceBetween)
                                        .with_gap(t.gap_sm),
                                    |ui| {
                                        ui.vstack(LayoutStyle::fill_width().with_gap(2), |ui| {
                                            ui.text(
                                                &comic.title,
                                                TextStyle::new(t.body_size, t.palette.ink)
                                                    .with_bold(true)
                                                    .with_max_lines(1),
                                            );
                                            let sub = format!("{} · {}", comic.author, comic.genre);
                                            ui.text(
                                                &sub,
                                                TextStyle::new(t.meta_size, t.palette.muted)
                                                    .with_max_lines(1),
                                            );
                                        });
                                        let ch = i18n::format(
                                            "eink_badge_ch",
                                            &[("count", comic.chapter_count.to_string())],
                                        );
                                        ui.text(
                                            &ch,
                                            TextStyle::new(t.meta_size, t.palette.secondary)
                                                .with_align(TextAlign::Right),
                                        );
                                    },
                                );
                            },
                        );
                        ui.on_touch(
                            row,
                            BiliAction::OpenDetail(comic.id.clone()),
                            PressStyle::InvertBinary,
                        );
                    }
                }
            });

            if self.ime.is_open() {
                touch_keyboard(ui, &self.ime, dict, BiliAction::ImeKey);
            } else {
                self.render_bottom_nav(ui, 1);
            }
        });
    }

    fn render_detail(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let Some(comic_id) = self.selected_comic_id.as_deref() else {
            self.render_shelf(ui);
            return;
        };
        let Some(detail) = self.core.detail_for(comic_id) else {
            self.render_shelf(ui);
            return;
        };
        let comic = &detail.comic;
        let per_page = if t.scribe { 8 } else { 5 };
        let total_pages = detail.episodes.len().div_ceil(per_page).max(1);
        let cur_page = self.detail_episode_page.clamp(1, total_pages);
        let start = (cur_page - 1) * per_page;
        let visible_eps = &detail.episodes[start..detail.episodes.len().min(start + per_page)];
        let cover_w = if t.scribe { 180 } else { 132 };
        let cover_h = if t.scribe { 240 } else { 176 };

        let read_label = if comic.progress > 0 {
            i18n::text("eink_detail_continue")
        } else {
            i18n::text("eink_detail_read")
        };
        let fav_label = if comic.favorite {
            i18n::text("eink_detail_faved")
        } else {
            i18n::text("eink_detail_fav")
        };
        let dl_label = i18n::text("eink_detail_dl");
        let ch_count = i18n::format("eink_badge_ch", &[("count", comic.chapter_count.to_string())]);

        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                &comic.title,
                Some((IconId::Back, BiliAction::Navigate(Screen::Shelf))),
                Some((IconId::Bookmark, BiliAction::ToggleFavorite(comic.id.clone()))),
            );

            ui.panel(
                LayoutStyle::fill_width()
                    .with_padding(Edges::vh(t.gap_md, t.margin))
                    .with_gap(t.gap_md),
                BoxStyle::bordered(Some(t.palette.paper), t.palette.line, t.rule_width),
                |ui| {
                    ui.hstack(
                        LayoutStyle::fill_width()
                            .with_align(Align::Start)
                            .with_gap(t.gap_md),
                        |ui| {
                            if let Some(cover) = self.cover_for(&comic.id) {
                                ui.panel(
                                    LayoutStyle::fixed(cover_w, cover_h),
                                    BoxStyle::bordered(
                                        Some(t.palette.pale),
                                        t.palette.line,
                                        t.rule_width,
                                    ),
                                    |ui| {
                                        ui.image(cover, ImageFit::Cover, LayoutStyle::fill());
                                    },
                                );
                            } else {
                                ui.panel(
                                    LayoutStyle::fixed(cover_w, cover_h)
                                        .with_align(Align::Center)
                                        .with_justify(Justify::Center),
                                    BoxStyle::dashed(
                                        Some(t.palette.pale),
                                        t.palette.line,
                                        t.control_border,
                                    ),
                                    |ui| {
                                        ui.icon(IconId::Book, t.icon_size + 8, t.palette.muted, false);
                                    },
                                );
                            }

                            ui.vstack(LayoutStyle::fill_width().with_gap(t.gap_sm), |ui| {
                                ui.text_with_layout(
                                    &comic.title,
                                    TextStyle::new(t.heading_size, t.palette.ink)
                                        .with_bold(true)
                                        .with_max_lines(2),
                                    LayoutStyle::fill_width(),
                                );
                                let meta = format!("{} · {} · {}", comic.author, comic.genre, ch_count);
                                ui.text_with_layout(
                                    &meta,
                                    TextStyle::new(t.caption_size, t.palette.secondary)
                                        .with_max_lines(1),
                                    LayoutStyle::fill_width(),
                                );
                                if !comic.description.is_empty() {
                                    ui.text_with_layout(
                                        &comic.description,
                                        TextStyle::new(t.meta_size, t.palette.muted)
                                            .with_max_lines(3),
                                        LayoutStyle::fill_width(),
                                    );
                                }
                                ui.hstack(
                                    LayoutStyle::fill_width()
                                        .with_gap(t.gap_sm)
                                        .with_align(Align::Center),
                                    |ui| {
                                        action_button(
                                            ui,
                                            &read_label,
                                            Some(IconId::Book),
                                            true,
                                            true,
                                            Some(BiliAction::OpenReader {
                                                comic_id: comic.id.clone(),
                                                episode_index: None,
                                            }),
                                        );
                                        action_button(
                                            ui,
                                            &fav_label,
                                            Some(IconId::Bookmark),
                                            false,
                                            true,
                                            Some(BiliAction::ToggleFavorite(comic.id.clone())),
                                        );
                                        action_button(
                                            ui,
                                            &dl_label,
                                            Some(IconId::Download),
                                            false,
                                            true,
                                            Some(BiliAction::DownloadComic(comic.id.clone())),
                                        );
                                    },
                                );
                            });
                        },
                    );
                },
            );

            ui.vstack(LayoutStyle::fill(), |ui| {
                let row_h = t.row_height.max(t.touch);
                let s_cur = i18n::text("eink_detail_ep_current");
                let s_read = i18n::text("eink_detail_ep_read");
                let s_unread = i18n::text("eink_detail_ep_unread");
                for (offset, ep) in visible_eps.iter().enumerate() {
                    let abs_idx = start + offset;
                    let is_current = comic.last_episode_id.as_deref() == Some(ep.id.as_str());
                    let ep_title = if ep.title.is_empty() {
                        i18n::format("common_chapter", &[("episode", ep.short_title.clone())])
                    } else {
                        ep.title.clone()
                    };
                    let status = if is_current {
                        s_cur.as_str()
                    } else if ep.read {
                        s_read.as_str()
                    } else {
                        s_unread.as_str()
                    };
                    let row = ui.panel(
                        LayoutStyle::fill_width()
                            .with_height(Size::Fixed(row_h))
                            .with_padding(Edges::vh(0, t.margin)),
                        BoxStyle::bordered(
                            Some(if is_current {
                                t.palette.pale
                            } else {
                                t.palette.paper
                            }),
                            t.palette.weak_line,
                            t.rule_width,
                        ),
                        |ui| {
                            ui.hstack(
                                LayoutStyle::fill()
                                    .with_align(Align::Center)
                                    .with_justify(Justify::SpaceBetween)
                                    .with_gap(t.gap_sm),
                                |ui| {
                                    ui.text_with_layout(
                                        &ep_title,
                                        TextStyle::new(t.body_size, t.palette.ink)
                                            .with_bold(is_current)
                                            .with_max_lines(1),
                                        LayoutStyle::fill_width(),
                                    );
                                    ui.text(
                                        status,
                                        TextStyle::new(t.meta_size, t.palette.muted)
                                            .with_align(TextAlign::Right),
                                    );
                                },
                            );
                        },
                    );
                    ui.on_touch(
                        row,
                        BiliAction::OpenReader {
                            comic_id: comic.id.clone(),
                            episode_index: Some(abs_idx),
                        },
                        PressStyle::InvertBinary,
                    );
                }
            });

            page_bar(
                ui,
                cur_page,
                total_pages,
                (cur_page > 1).then_some(BiliAction::DetailEpisodePage(-1)),
                (cur_page < total_pages).then_some(BiliAction::DetailEpisodePage(1)),
            );
        });
    }

    fn render_reader(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let Some(session) = self.reader.as_ref() else {
            self.render_shelf(ui);
            return;
        };

        let scene = self.current_page_scene();
        let page_img = match scene {
            PageScene::FullBleedRaster(img) => img,
            PageScene::Composite(_) => {
                let geom = self.core.surface_geom;
                synthetic_manga_page(
                    geom.fb_width,
                    geom.fb_height,
                    geom.rotation,
                    geom.inverted_gray8,
                    session.page_index,
                    self.core.prefs.dither,
                )
            }
        };

        // Direct scanout fast path: when chrome, lightbox, and toast are hidden,
        // emit ONLY a single full-bleed `DrawImage` command so `EinkRuntime` hits
        // Wave 2B's `detect_direct_scanout_image` / `present_direct_scanout`.
        if !self.unified_reader.chrome_visible()
            && self.unified_reader.lightbox().is_none()
            && self.toast_message.is_none()
        {
            ui.zstack(LayoutStyle::fill(), |ui| {
                ui.image(page_img, ImageFit::Stretch, LayoutStyle::fill());
            });
            return;
        }

        let toc = self.current_reader_toc();
        ui.zstack(LayoutStyle::fill(), |ui| {
            ui.image(page_img, ImageFit::Stretch, LayoutStyle::fill());

            if let Some(lb) = self.unified_reader.lightbox() {
                self.render_reader_lightbox(ui, lb);
                return;
            }

            if self.unified_reader.chrome_visible() {
                self.render_unified_reader_chrome(ui, session, &toc);
            }

            if let Some(msg) = self.toast_message.as_deref() {
                ui.vstack(
                    LayoutStyle::fill()
                        .with_padding(Edges::all(t.margin))
                        .with_align(Align::Center)
                        .with_justify(Justify::End),
                    |ui| {
                        let tnode = toast(ui, msg);
                        ui.on_touch(tnode, BiliAction::DismissToast, PressStyle::None);
                    },
                );
            }
        });
    }

    fn render_reader_pill(
        &self,
        ui: &mut Ui<'_, BiliAction>,
        label: &str,
        width: u16,
        active: bool,
        enabled: bool,
        on_tap: Option<BiliAction>,
    ) {
        let t = *ui.theme();
        let (accent_bg, accent_fg) = if t.dark_surface {
            (Gray::WHITE, Gray::BLACK)
        } else {
            (Gray::BLACK, Gray::WHITE)
        };
        let (bg, fg, border) = if !enabled {
            (t.palette.pale, t.palette.disabled, t.palette.weak_line)
        } else if active {
            (accent_bg, accent_fg, accent_bg)
        } else {
            (t.palette.paper, t.palette.ink, t.palette.ink)
        };
        let btn = ui.panel(
            LayoutStyle::fixed(width.max(t.touch), t.touch)
                .with_align(Align::Center)
                .with_justify(Justify::Center),
            BoxStyle::bordered(Some(bg), border, t.control_border),
            |ui| {
                ui.text(
                    label,
                    TextStyle::new(t.caption_size, fg)
                        .with_bold(active)
                        .with_align(TextAlign::Center)
                        .with_max_lines(1),
                );
            },
        );
        if enabled && let Some(act) = on_tap {
            ui.on_touch(btn, act, PressStyle::InvertBinary);
        }
    }

    fn render_reader_lightbox(&self, ui: &mut Ui<'_, BiliAction>, lb: &ImageLightboxState) {
        let t = *ui.theme();
        let zoom_text = format!("{:.0}%", lb.zoom_pan.zoom * 100.0);
        let default_caption = i18n::text("eink_reader_lightbox_title");
        let caption = lb.caption.as_deref().unwrap_or(default_caption.as_str());
        let target_w = t.logical_width.saturating_sub(u32::from(t.margin) * 2).max(64);
        let target_h = t
            .logical_height
            .saturating_sub(u32::from(t.header_height) + u32::from(t.toolbar_height) + 32)
            .max(64);
        let view_img = lb.render_image(target_w, target_h);

        ui.modal_barrier(
            LayoutStyle::fill(),
            BoxStyle::solid(t.palette.paper),
            None,
            |ui| {
                ui.vstack(LayoutStyle::fill(), |ui| {
                    ui.panel(
                        LayoutStyle::fill_width()
                            .with_height(Size::Fixed(t.header_height))
                            .with_padding(Edges::vh(0, t.gap_md)),
                        BoxStyle::bordered(Some(t.palette.paper), t.palette.ink, t.control_border),
                        |ui| {
                            ui.hstack(
                                LayoutStyle::fill()
                                    .with_align(Align::Center)
                                    .with_gap(t.gap_sm),
                                |ui| {
                                    ui.text_with_layout(
                                        caption,
                                        TextStyle::new(t.heading_size, t.palette.ink)
                                            .with_bold(true)
                                            .with_max_lines(1),
                                        LayoutStyle::fill_width(),
                                    );
                                    ui.text_with_layout(
                                        &zoom_text,
                                        TextStyle::new(t.caption_size, t.palette.secondary)
                                            .with_bold(true)
                                            .with_align(TextAlign::Center),
                                        LayoutStyle::fixed(64, t.touch),
                                    );
                                    self.render_reader_pill(
                                        ui,
                                        "-",
                                        t.touch,
                                        false,
                                        lb.is_zoomed(),
                                        Some(BiliAction::Reader(ReaderAction::LightboxZoomStep(-1))),
                                    );
                                    self.render_reader_pill(
                                        ui,
                                        "1:1",
                                        t.touch + 12,
                                        false,
                                        lb.is_zoomed(),
                                        Some(BiliAction::Reader(ReaderAction::LightboxResetZoom)),
                                    );
                                    self.render_reader_pill(
                                        ui,
                                        "+",
                                        t.touch,
                                        false,
                                        lb.zoom_pan.zoom < 2.99,
                                        Some(BiliAction::Reader(ReaderAction::LightboxZoomStep(1))),
                                    );
                                    icon_button(
                                        ui,
                                        IconId::Close,
                                        false,
                                        BiliAction::Reader(ReaderAction::CloseLightbox),
                                    );
                                },
                            );
                        },
                    );
                    ui.panel(
                        LayoutStyle::fill().with_padding(Edges::all(t.gap_md)),
                        BoxStyle::solid(t.palette.paper),
                        |ui| {
                            ui.image(view_img, ImageFit::Contain, LayoutStyle::fill());
                        },
                    );
                });
            },
        );
    }

    fn render_unified_reader_chrome(
        &self,
        ui: &mut Ui<'_, BiliAction>,
        session: &ReaderSession,
        toc: &[TocItem],
    ) {
        let t = *ui.theme();
        let ctrl = &self.unified_reader;
        let max_top_slots = if t.scribe { 3 } else { 1 };
        let top_slots: Vec<&ReaderExtensionSlot> = ctrl
            .panel
            .extensions
            .iter()
            .filter(|s| s.placement == SlotPlacement::TopBar)
            .take(max_top_slots)
            .collect();

        let progress_ratio = if session.total_pages <= 1 {
            1.0
        } else {
            (session.page_index as f32) / ((session.total_pages - 1) as f32)
        };
        let page_label = format!("{} / {}", session.page_index + 1, session.total_pages);
        let active_tab = ctrl.panel.active_tab;

        ui.vstack(LayoutStyle::fill(), |ui| {
            // Top bar with Back, title/chapter, TopBar extension slots, and bookmark.
            ui.panel(
                LayoutStyle::fill_width()
                    .with_height(Size::Fixed(t.header_height))
                    .with_padding(Edges::vh(0, t.gap_md)),
                BoxStyle::bordered(Some(t.palette.paper), t.palette.ink, t.control_border),
                |ui| {
                    ui.hstack(
                        LayoutStyle::fill()
                            .with_align(Align::Center)
                            .with_gap(t.gap_sm),
                        |ui| {
                            icon_button(
                                ui,
                                IconId::Back,
                                false,
                                BiliAction::Reader(ReaderAction::Back),
                            );
                            ui.vstack(
                                LayoutStyle::fill_width().with_justify(Justify::Center),
                                |ui| {
                                    ui.text(
                                        ctrl.title(),
                                        TextStyle::new(t.heading_size, t.palette.ink)
                                            .with_bold(true)
                                            .with_max_lines(1),
                                    );
                                    if !ctrl.chapter_title().is_empty() {
                                        ui.text(
                                            ctrl.chapter_title(),
                                            TextStyle::new(t.meta_size, t.palette.muted)
                                                .with_max_lines(1),
                                        );
                                    }
                                },
                            );
                            for slot in top_slots {
                                let chip_w = if t.scribe { 116 } else { 96 };
                                self.render_reader_pill(
                                    ui,
                                    &slot.label,
                                    chip_w,
                                    slot.active,
                                    true,
                                    Some(BiliAction::Reader(ReaderAction::Extension(
                                        slot.id.clone(),
                                    ))),
                                );
                            }
                            icon_button(
                                ui,
                                IconId::Bookmark,
                                ctrl.is_current_bookmarked(),
                                BiliAction::Reader(ReaderAction::ToggleBookmark),
                            );
                        },
                    );
                },
            );

            // Middle flex ZStack: transparent dismiss area (leaves center manga pixels untouched!)
            // plus docked unified ReaderControlPanel when a tab is active.
            ui.zstack(LayoutStyle::fill().with_justify(Justify::End), |ui| {
                let dismiss = ui.panel(LayoutStyle::fill(), BoxStyle::default(), |_| {});
                ui.on_touch(
                    dismiss,
                    BiliAction::Reader(ReaderAction::CloseChrome),
                    PressStyle::None,
                );
                if active_tab != ReaderPanelTab::None {
                    self.render_unified_control_panel(ui, toc);
                }
            });

            // Compact shared bottom toolbar keeping chrome-toggle dirty ratio < 25% on KSC & KPW6.
            let b_toc = i18n::text("eink_reader_ep_btn");
            let b_bm = i18n::text("eink_reader_tab_bookmarks");
            let b_disp = i18n::text("eink_reader_light_btn");
            let b_comic = i18n::text("eink_reader_read_btn");
            let b_more = i18n::text("eink_reader_tab_more");
            reader_toolbar(
                ui,
                &[
                    (
                        IconId::Toc,
                        &b_toc,
                        active_tab == ReaderPanelTab::Toc,
                        BiliAction::Reader(ReaderAction::SelectTab(ReaderPanelTab::Toc)),
                    ),
                    (
                        IconId::Bookmark,
                        &b_bm,
                        active_tab == ReaderPanelTab::Bookmarks,
                        BiliAction::Reader(ReaderAction::SelectTab(ReaderPanelTab::Bookmarks)),
                    ),
                    (
                        IconId::Light,
                        &b_disp,
                        active_tab == ReaderPanelTab::Display,
                        BiliAction::Reader(ReaderAction::SelectTab(ReaderPanelTab::Display)),
                    ),
                    (
                        IconId::Sliders,
                        &b_comic,
                        active_tab == ReaderPanelTab::ModeSettings,
                        BiliAction::Reader(ReaderAction::SelectTab(ReaderPanelTab::ModeSettings)),
                    ),
                    (
                        IconId::More,
                        &b_more,
                        active_tab == ReaderPanelTab::Extensions,
                        BiliAction::Reader(ReaderAction::SelectTab(ReaderPanelTab::Extensions)),
                    ),
                ],
                progress_ratio,
                &page_label,
            );
        });
    }

    fn render_unified_control_panel(&self, ui: &mut Ui<'_, BiliAction>, toc: &[TocItem]) {
        let t = *ui.theme();
        let ctrl = &self.unified_reader;
        ui.panel(
            LayoutStyle::fill_width()
                .with_padding(Edges::all(t.gap_md))
                .with_gap(t.gap_sm),
            BoxStyle::bordered(Some(t.palette.paper), t.palette.ink, t.popup_border),
            |ui| match ctrl.panel.active_tab {
                ReaderPanelTab::None => {}
                ReaderPanelTab::Toc => {
                    let per_page = if t.scribe { 6 } else { 4 };
                    let total_pages = toc.len().div_ceil(per_page).max(1);
                    let cur_page = ctrl.panel.toc_page.min(total_pages - 1);
                    let start = cur_page * per_page;
                    let end = (start + per_page).min(toc.len());
                    ui.text(
                        &format!("{} ({}/{})", i18n::text("read_toc"), cur_page + 1, total_pages),
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    if toc.is_empty() {
                        let empty_toc = i18n::text("eink_reader_toc_empty");
                        empty_state(ui, IconId::Toc, &empty_toc, None, None);
                        return;
                    }
                    for item in &toc[start..end] {
                        let is_current = item.chapter_index == ctrl.chapter_index();
                        let row = ui.panel(
                            LayoutStyle::fill_width()
                                .with_height(Size::Fixed(t.touch))
                                .with_padding(Edges::vh(0, t.gap_md)),
                            BoxStyle::bordered(
                                Some(t.palette.paper),
                                t.palette.weak_line,
                                t.rule_width,
                            ),
                            |ui| {
                                ui.hstack(
                                    LayoutStyle::fill()
                                        .with_align(Align::Center)
                                        .with_justify(Justify::SpaceBetween)
                                        .with_gap(t.gap_sm),
                                    |ui| {
                                        ui.text_with_layout(
                                            &item.title,
                                            TextStyle::new(t.body_size, t.palette.ink)
                                                .with_bold(is_current)
                                                .with_max_lines(1),
                                            LayoutStyle::fill_width(),
                                        );
                                        if let Some(meta) = &item.meta {
                                            ui.text_with_layout(
                                                meta,
                                                TextStyle::new(t.meta_size, t.palette.muted)
                                                    .with_align(TextAlign::Right)
                                                    .with_max_lines(1),
                                                LayoutStyle::fixed(72, t.touch),
                                            );
                                        }
                                        if is_current {
                                            ui.icon(IconId::Check, t.icon_size, t.palette.ink, true);
                                        }
                                    },
                                );
                            },
                        );
                        ui.on_touch(
                            row,
                            BiliAction::Reader(ReaderAction::SelectChapter(item.chapter_index)),
                            PressStyle::InvertBinary,
                        );
                    }
                    if total_pages > 1 {
                        let prev_lbl = i18n::text("eink_reader_prev_page_btn");
                        let next_lbl = i18n::text("eink_reader_next_page_btn");
                        ui.hstack(
                            LayoutStyle::fill_width()
                                .with_justify(Justify::SpaceBetween)
                                .with_align(Align::Center),
                            |ui| {
                                action_button(
                                    ui,
                                    &prev_lbl,
                                    Some(IconId::Prev),
                                    false,
                                    cur_page > 0,
                                    Some(BiliAction::Reader(ReaderAction::TocPageStep(-1))),
                                );
                                ui.text(
                                    &format!("{} / {}", cur_page + 1, total_pages),
                                    TextStyle::new(t.caption_size, t.palette.secondary),
                                );
                                action_button(
                                    ui,
                                    &next_lbl,
                                    Some(IconId::Next),
                                    false,
                                    cur_page + 1 < total_pages,
                                    Some(BiliAction::Reader(ReaderAction::TocPageStep(1))),
                                );
                            },
                        );
                    }
                }
                ReaderPanelTab::Bookmarks => {
                    let bm_hdr = i18n::text("eink_reader_tab_bookmarks");
                    ui.text(
                        &bm_hdr,
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    let bookmarks = ctrl.bookmarks();
                    if bookmarks.is_empty() {
                        let empty_t = i18n::text("eink_reader_bm_empty_title");
                        let empty_h = i18n::text("eink_reader_bm_empty_hint");
                        let add_lbl = i18n::text("eink_reader_bm_add");
                        empty_state(
                            ui,
                            IconId::Bookmark,
                            &empty_t,
                            Some(&empty_h),
                            Some((&add_lbl, BiliAction::Reader(ReaderAction::ToggleBookmark))),
                        );
                        return;
                    }
                    let max_rows = if t.scribe { 6 } else { 4 };
                    for (idx, bm) in bookmarks.iter().take(max_rows).enumerate() {
                        ui.hstack(
                            LayoutStyle::fill_width()
                                .with_height(Size::Fixed(t.touch))
                                .with_align(Align::Center)
                                .with_gap(t.gap_sm),
                            |ui| {
                                let row = ui.panel(
                                    LayoutStyle::fill()
                                        .with_padding(Edges::vh(0, t.gap_md))
                                        .with_align(Align::Start)
                                        .with_justify(Justify::Center),
                                    BoxStyle::bordered(
                                        Some(t.palette.paper),
                                        t.palette.weak_line,
                                        t.rule_width,
                                    ),
                                    |ui| {
                                        ui.text(
                                            &bm.label,
                                            TextStyle::new(t.body_size, t.palette.ink)
                                                .with_max_lines(1),
                                        );
                                    },
                                );
                                ui.on_touch(
                                    row,
                                    BiliAction::Reader(ReaderAction::JumpToBookmark(idx)),
                                    PressStyle::InvertBinary,
                                );
                                icon_button(
                                    ui,
                                    IconId::Trash,
                                    false,
                                    BiliAction::Reader(ReaderAction::RemoveBookmark(idx)),
                                );
                            },
                        );
                    }
                }
                ReaderPanelTab::Display => {
                    let d = ctrl.panel.display;
                    let disp_hdr = i18n::text("eink_reader_display_title");
                    let bright_lbl = i18n::text("eink_reader_brightness");
                    let warmth_lbl = i18n::text("eink_reader_warmth");
                    let hq_lbl = i18n::text("eink_reader_refresh_hq");
                    let bal_lbl = i18n::text("eink_reader_refresh_bal");
                    let fast_lbl = i18n::text("eink_reader_refresh_fast");
                    let full_lbl = i18n::text("eink_reader_full_refresh");
                    let lb_lbl = i18n::text("eink_reader_open_lightbox");
                    ui.text(
                        &disp_hdr,
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    toggle_row(
                        ui,
                        &i18n::text("eink_acct_dark_mode"),
                        None,
                        d.dark_mode,
                        BiliAction::Reader(ReaderAction::ToggleDarkMode),
                    );
                    slider(
                        ui,
                        &bright_lbl,
                        i32::from(d.frontlight_brightness),
                        0,
                        i32::from(FRONTLIGHT_MAX_LEVEL),
                        2,
                        Some(&format!("{}/{}", d.frontlight_brightness, FRONTLIGHT_MAX_LEVEL)),
                        |val| {
                            BiliAction::Reader(ReaderAction::SetFrontlightBrightness(
                                val.clamp(0, i32::from(FRONTLIGHT_MAX_LEVEL)) as u8,
                            ))
                        },
                    );
                    if d.supports_warmth && t.scribe {
                        slider(
                            ui,
                            &warmth_lbl,
                            i32::from(d.frontlight_warmth),
                            0,
                            i32::from(FRONTLIGHT_MAX_LEVEL),
                            2,
                            Some(&format!("{}/{}", d.frontlight_warmth, FRONTLIGHT_MAX_LEVEL)),
                            |val| {
                                BiliAction::Reader(ReaderAction::SetFrontlightWarmth(
                                    val.clamp(0, i32::from(FRONTLIGHT_MAX_LEVEL)) as u8,
                                ))
                            },
                        );
                    }
                    let refresh_idx = match d.refresh_preset {
                        RefreshPreset::HighQuality => 0,
                        RefreshPreset::Normal | RefreshPreset::KindleSwipe => 1,
                        RefreshPreset::Fast => 2,
                    };
                    segmented_control(
                        ui,
                        &[
                            (
                                &hq_lbl,
                                BiliAction::Reader(ReaderAction::SetRefreshPreset(
                                    RefreshPreset::HighQuality,
                                )),
                            ),
                            (
                                &bal_lbl,
                                BiliAction::Reader(ReaderAction::SetRefreshPreset(
                                    RefreshPreset::Normal,
                                )),
                            ),
                            (
                                &fast_lbl,
                                BiliAction::Reader(ReaderAction::SetRefreshPreset(
                                    RefreshPreset::Fast,
                                )),
                            ),
                        ],
                        refresh_idx,
                    );
                    ui.hstack(
                        LayoutStyle::fill_width()
                            .with_align(Align::Center)
                            .with_justify(Justify::SpaceBetween)
                            .with_gap(t.gap_sm),
                        |ui| {
                            action_button(
                                ui,
                                &full_lbl,
                                Some(IconId::Refresh),
                                false,
                                true,
                                Some(BiliAction::Reader(ReaderAction::TriggerFullRefresh)),
                            );
                            action_button(
                                ui,
                                &lb_lbl,
                                Some(IconId::Search),
                                false,
                                true,
                                Some(BiliAction::Reader(ReaderAction::OpenLightbox)),
                            );
                        },
                    );
                }
                ReaderPanelTab::ModeSettings => {
                    let ControlProfile::Comic(comic) = &ctrl.panel.profile else {
                        return;
                    };
                    let l_single = i18n::text("eink_reader_layout_single");
                    let l_spread = i18n::text("eink_reader_layout_spread");
                    let l_strip = i18n::text("eink_reader_layout_strip");
                    let l_panel = i18n::text("eink_reader_layout_panel");
                    let d_rtl = i18n::text("eink_reader_dir_rtl");
                    let d_ltr = i18n::text("eink_reader_dir_ltr");
                    let d_vert = i18n::text("eink_reader_dir_vert");
                    let di_off = i18n::text("eink_reader_dither_off");
                    let di_bn = i18n::text("eink_reader_dither_bluenoise");
                    let di_fs = i18n::text("eink_reader_dither_floyd");
                    let l_contrast = i18n::text("eink_reader_contrast");
                    let l_crop = i18n::text("eink_reader_smart_crop");
                    let l_sharpen = i18n::format(
                        "eink_reader_sharpen",
                        &[("value", format!("{:.1}", comic.sharpen))],
                    );
                    let l_reset = i18n::text("eink_reader_zoom_reset");
                    ui.text(
                        &i18n::text("read_settings"),
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    let layout_idx = match comic.layout_mode {
                        ComicLayoutMode::Single => 0,
                        ComicLayoutMode::DoubleSpread => 1,
                        ComicLayoutMode::VerticalStrip => 2,
                        ComicLayoutMode::PanelSplit => 3,
                    };
                    segmented_control(
                        ui,
                        &[
                            (
                                &l_single,
                                BiliAction::Reader(ReaderAction::SetComicLayout(
                                    ComicLayoutMode::Single,
                                )),
                            ),
                            (
                                &l_spread,
                                BiliAction::Reader(ReaderAction::SetComicLayout(
                                    ComicLayoutMode::DoubleSpread,
                                )),
                            ),
                            (
                                &l_strip,
                                BiliAction::Reader(ReaderAction::SetComicLayout(
                                    ComicLayoutMode::VerticalStrip,
                                )),
                            ),
                            (
                                &l_panel,
                                BiliAction::Reader(ReaderAction::SetComicLayout(
                                    ComicLayoutMode::PanelSplit,
                                )),
                            ),
                        ],
                        layout_idx,
                    );
                    let dir_idx = match comic.direction {
                        ComicDirection::Rtl => 0,
                        ComicDirection::Ltr => 1,
                        ComicDirection::Vertical => 2,
                    };
                    segmented_control(
                        ui,
                        &[
                            (
                                &d_rtl,
                                BiliAction::Reader(ReaderAction::SetComicDirection(
                                    ComicDirection::Rtl,
                                )),
                            ),
                            (
                                &d_ltr,
                                BiliAction::Reader(ReaderAction::SetComicDirection(
                                    ComicDirection::Ltr,
                                )),
                            ),
                            (
                                &d_vert,
                                BiliAction::Reader(ReaderAction::SetComicDirection(
                                    ComicDirection::Vertical,
                                )),
                            ),
                        ],
                        dir_idx,
                    );
                    let dither_idx = match comic.dither {
                        kindle_imaging::SpatialDither::Off => 0,
                        kindle_imaging::SpatialDither::Bayer8 => 1,
                        kindle_imaging::SpatialDither::BlueNoise => 2,
                        kindle_imaging::SpatialDither::FloydSteinberg => 3,
                    };
                    segmented_control(
                        ui,
                        &[
                            (
                                &di_off,
                                BiliAction::Reader(ReaderAction::SetComicDither(
                                    kindle_imaging::SpatialDither::Off,
                                )),
                            ),
                            (
                                "Bayer8",
                                BiliAction::Reader(ReaderAction::SetComicDither(
                                    kindle_imaging::SpatialDither::Bayer8,
                                )),
                            ),
                            (
                                &di_bn,
                                BiliAction::Reader(ReaderAction::SetComicDither(
                                    kindle_imaging::SpatialDither::BlueNoise,
                                )),
                            ),
                            (
                                &di_fs,
                                BiliAction::Reader(ReaderAction::SetComicDither(
                                    kindle_imaging::SpatialDither::FloydSteinberg,
                                )),
                            ),
                        ],
                        dither_idx,
                    );
                    slider(
                        ui,
                        &l_contrast,
                        comic.contrast,
                        -60,
                        60,
                        10,
                        Some(&format!("{:+}", comic.contrast)),
                        |val| BiliAction::Reader(ReaderAction::SetComicContrast(val)),
                    );
                    ui.hstack(
                        LayoutStyle::fill_width()
                            .with_align(Align::Center)
                            .with_justify(Justify::SpaceBetween)
                            .with_gap(t.gap_sm),
                        |ui| {
                            filter_chip(
                                ui,
                                &l_crop,
                                comic.smart_crop,
                                BiliAction::Reader(ReaderAction::ToggleSmartCrop),
                            );
                            filter_chip(
                                ui,
                                &l_sharpen,
                                comic.sharpen > 0.05,
                                BiliAction::Reader(ReaderAction::SetComicSharpenPercent(
                                    if comic.sharpen > 0.05 { 0 } else { 80 },
                                )),
                            );
                            action_button(
                                ui,
                                &l_reset,
                                None,
                                false,
                                true,
                                Some(BiliAction::Reader(ReaderAction::ResetComicZoom)),
                            );
                        },
                    );
                }
                ReaderPanelTab::Extensions => {
                    let ext_hdr = i18n::text("eink_reader_ext_title");
                    ui.text(
                        &ext_hdr,
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    if let Some(wallet) = self.core.wallet_summary.as_deref() {
                        ui.text(
                            wallet,
                            TextStyle::new(t.meta_size, t.palette.muted).with_max_lines(1),
                        );
                    }
                    for slot in &ctrl.panel.extensions {
                        toggle_row(
                            ui,
                            &slot.label,
                            None,
                            slot.active,
                            BiliAction::Reader(ReaderAction::Extension(slot.id.clone())),
                        );
                    }
                }
            },
        );
    }

    fn render_downloads(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let per_page = if t.scribe { 8 } else { 5 };
        let total_pages = self.core.downloads.len().div_ceil(per_page).max(1);
        let cur_page = self.downloads_page.clamp(1, total_pages);
        let start = (cur_page - 1) * per_page;
        let visible =
            &self.core.downloads[start..self.core.downloads.len().min(start + per_page)];
        let hdr = i18n::text("dl_title");

        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                &hdr,
                None,
                Some((IconId::Trash, BiliAction::ClearImageCache)),
            );
            ui.vstack(LayoutStyle::fill(), |ui| {
                if visible.is_empty() {
                    let et = i18n::text("eink_dl_empty_title");
                    let eh = i18n::text("eink_dl_empty_hint");
                    let btn = i18n::text("eink_dl_go_shelf");
                    empty_state(
                        ui,
                        IconId::Download,
                        &et,
                        Some(&eh),
                        Some((&btn, BiliAction::Navigate(Screen::Shelf))),
                    );
                } else {
                    let row_h = (t.row_height + 16).max(t.touch + 12);
                    let l_resume = i18n::text("dl_resume");
                    let l_pause = i18n::text("dl_pause");
                    for rec in visible {
                        let status_key = match rec.status {
                            DownloadStatus::Completed => "eink_dl_status_done",
                            DownloadStatus::Running => "eink_dl_status_active",
                            DownloadStatus::Queued => "eink_dl_status_queued",
                            DownloadStatus::Paused => "eink_dl_status_paused",
                            DownloadStatus::Failed => "eink_dl_status_failed",
                            DownloadStatus::Cancelled => "eink_dl_status_canceled",
                        };
                        let status_label = i18n::text(status_key);
                        let detail_line = format!(
                            "{} · {}/{} · {}",
                            rec.title, rec.completed_pages, rec.total_pages, status_label
                        );
                        ui.panel(
                            LayoutStyle::fill_width()
                                .with_height(Size::Fixed(row_h))
                                .with_padding(Edges::vh(t.gap_sm, t.margin)),
                            BoxStyle::bordered(
                                Some(t.palette.paper),
                                t.palette.weak_line,
                                t.rule_width,
                            ),
                            |ui| {
                                ui.hstack(
                                    LayoutStyle::fill()
                                        .with_align(Align::Center)
                                        .with_justify(Justify::SpaceBetween)
                                        .with_gap(t.gap_sm),
                                    |ui| {
                                        ui.vstack(LayoutStyle::fill_width().with_gap(2), |ui| {
                                            ui.text(
                                                &rec.comic_title,
                                                TextStyle::new(t.body_size, t.palette.ink)
                                                    .with_bold(true)
                                                    .with_max_lines(1),
                                            );
                                            ui.text(
                                                &detail_line,
                                                TextStyle::new(t.meta_size, t.palette.muted)
                                                    .with_max_lines(1),
                                            );
                                        });
                                        if matches!(
                                            rec.status,
                                            DownloadStatus::Queued
                                                | DownloadStatus::Running
                                                | DownloadStatus::Paused
                                                | DownloadStatus::Failed
                                        ) {
                                            let toggle_label =
                                                if rec.status == DownloadStatus::Paused {
                                                    l_resume.as_str()
                                                } else {
                                                    l_pause.as_str()
                                                };
                                            action_button(
                                                ui,
                                                toggle_label,
                                                None,
                                                false,
                                                true,
                                                Some(BiliAction::ToggleDownloadPause(
                                                    rec.id.clone(),
                                                )),
                                            );
                                            icon_button(
                                                ui,
                                                IconId::Close,
                                                false,
                                                BiliAction::CancelDownload(rec.id.clone()),
                                            );
                                        }
                                    },
                                );
                            },
                        );
                    }
                }
            });
            page_bar(
                ui,
                cur_page,
                total_pages,
                (cur_page > 1).then_some(BiliAction::DownloadsPage(-1)),
                (cur_page < total_pages).then_some(BiliAction::DownloadsPage(1)),
            );
            self.render_bottom_nav(ui, 2);
        });
    }

    fn render_account(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let qr_side: u16 = if t.scribe { 240 } else { 184 };
        let cache_mb = (self.core.storage_usage_bytes as f64) / (1024.0 * 1024.0);
        let device_meta = match self.core.wallet_summary.as_deref() {
            Some(wallet) => format!(
                "{} · {:.1} MB · {} p · {}",
                self.core.config.device.name(),
                cache_mb,
                self.pipeline.cached_page_count(),
                wallet
            ),
            None => format!(
                "{} · {:.1} MB · {} p",
                self.core.config.device.name(),
                cache_mb,
                self.pipeline.cached_page_count()
            ),
        };
        let hdr = i18n::text("acct_title");
        let btn_qr = i18n::text("auth_refresh_qr");
        let btn_sleep = i18n::text("eink_acct_preview_sleep");
        let lbl_dark = i18n::text("eink_acct_dark_mode");
        let hint_dark = i18n::text("eink_acct_dark_mode_hint");
        let lbl_sleep = i18n::text("eink_acct_sleep_cover");
        let hint_sleep = i18n::text("eink_acct_sleep_cover_hint");
        let btn_clear = i18n::text("eink_acct_clear_cache");
        let btn_exit = i18n::text("eink_acct_exit");

        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                &hdr,
                None,
                Some((IconId::Power, BiliAction::Quit)),
            );

            ui.vstack(
                LayoutStyle::fill()
                    .with_padding(Edges::vh(t.gap_md, t.margin))
                    .with_gap(t.gap_sm),
                |ui| {
                    ui.panel(
                        LayoutStyle::fill_width()
                            .with_padding(Edges::all(t.gap_md))
                            .with_gap(t.gap_md),
                        BoxStyle::bordered(
                            Some(t.palette.paper),
                            t.palette.line,
                            t.control_border,
                        ),
                        |ui| {
                            ui.hstack(
                                LayoutStyle::fill_width()
                                    .with_align(Align::Center)
                                    .with_gap(t.gap_md),
                                |ui| {
                                    if let Some(qr) = self.qr_image.clone() {
                                        ui.panel(
                                            LayoutStyle::fixed(qr_side, qr_side),
                                            BoxStyle::bordered(
                                                Some(Gray::WHITE),
                                                Gray::BLACK,
                                                2,
                                            )
                                            .with_surface_class(SurfaceClass::Binary),
                                            |ui| {
                                                ui.image(qr, ImageFit::Contain, LayoutStyle::fill());
                                            },
                                        );
                                    }
                                    ui.vstack(LayoutStyle::fill_width().with_gap(t.gap_sm), |ui| {
                                        ui.text(
                                            &self.core.account_name,
                                            TextStyle::new(t.heading_size, t.palette.ink)
                                                .with_bold(true),
                                        );
                                        ui.text_with_layout(
                                            &self.core.qr_status,
                                            TextStyle::new(t.caption_size, t.palette.secondary)
                                                .with_max_lines(2),
                                            LayoutStyle::fill_width(),
                                        );
                                        ui.text_with_layout(
                                            &device_meta,
                                            TextStyle::new(t.meta_size, t.palette.muted)
                                                .with_max_lines(2),
                                            LayoutStyle::fill_width(),
                                        );
                                        ui.hstack(
                                            LayoutStyle::fill_width().with_gap(t.gap_sm),
                                            |ui| {
                                                action_button(
                                                    ui,
                                                    &btn_qr,
                                                    Some(IconId::Refresh),
                                                    true,
                                                    true,
                                                    Some(BiliAction::RefreshQr),
                                                );
                                                action_button(
                                                    ui,
                                                    &btn_sleep,
                                                    Some(IconId::Power),
                                                    false,
                                                    true,
                                                    Some(BiliAction::EnterSleepCover),
                                                );
                                            },
                                        );
                                    });
                                },
                            );
                        },
                    );

                    toggle_row(
                        ui,
                        &lbl_dark,
                        Some(&hint_dark),
                        self.core.prefs.dark_mode,
                        BiliAction::ToggleDarkMode,
                    );
                    toggle_row(
                        ui,
                        &lbl_sleep,
                        Some(&hint_sleep),
                        self.core.prefs.sleep_cover_enabled,
                        BiliAction::ToggleSleepCover,
                    );
                    // Keep clean 64px tile separation so bottom action buttons get binary DU tiles.
                    ui.spacer(Size::Fixed(1), Size::Fixed(if t.scribe { 36 } else { 32 }));
                    ui.hstack(
                        LayoutStyle::fill_width()
                            .with_justify(Justify::SpaceBetween)
                            .with_gap(t.gap_sm),
                        |ui| {
                            action_button(
                                ui,
                                &btn_clear,
                                Some(IconId::Trash),
                                false,
                                true,
                                Some(BiliAction::ClearImageCache),
                            );
                            action_button(
                                ui,
                                &btn_exit,
                                Some(IconId::Power),
                                false,
                                true,
                                Some(BiliAction::Quit),
                            );
                        },
                    );
                },
            );

            self.render_bottom_nav(ui, 3);
        });
    }

    fn render_sleep(&self, ui: &mut Ui<'_, BiliAction>) {
        let (title, subtitle, cover) = self.current_sleep_cover();
        sleep_screen(ui, &title, Some(&subtitle), cover);
    }

    fn render_bottom_nav(&self, ui: &mut Ui<'_, BiliAction>, active_idx: usize) {
        let n_shelf = i18n::text("nav_shelf");
        let n_store = i18n::text("nav_store");
        let n_dl = i18n::text("nav_downloads");
        let n_acct = i18n::text("nav_account");
        bottom_nav(
            ui,
            &[
                (IconId::Book, &n_shelf, BiliAction::Navigate(Screen::Shelf)),
                (IconId::Search, &n_store, BiliAction::Navigate(Screen::Explore)),
                (
                    IconId::Download,
                    &n_dl,
                    BiliAction::Navigate(Screen::Downloads),
                ),
                (
                    IconId::Settings,
                    &n_acct,
                    BiliAction::Navigate(Screen::Account),
                ),
            ],
            active_idx,
        );
    }
}

impl EinkApp for BiliEinkApp {
    type Action = BiliAction;

    fn update(&mut self, action: BiliAction, ctx: &mut AppContext<BiliAction>) {
        match action {
            BiliAction::Navigate(target) => {
                if self.screen == Screen::Reader && target != Screen::Reader {
                    self.flush_reading_progress();
                }
                self.sort_popover_open = false;
                self.toast_message = None;
                self.screen = target;
                if target == Screen::Account {
                    self.ensure_qr_ready();
                    if self.backend.is_online_capable() && self.core.signed_in {
                        let _ = self.backend.send(BackendCommand::LoadWallet);
                    }
                }
                if target == Screen::Explore
                    && !self.core.online_explore_by_tab.contains_key(&self.explore_tab)
                    && self.backend.is_online_capable()
                {
                    let _ = self
                        .backend
                        .send(BackendCommand::LoadExplore { tab: self.explore_tab });
                }
                if target == Screen::Search {
                    let title = i18n::text("eink_search_title");
                    self.search_input
                        .open_ime(&mut self.ime, SearchFieldTarget::Catalog, &title, false);
                } else {
                    self.ime.close();
                    self.search_input.set_focused(false);
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetShelfFilter(filter) => {
                self.shelf_filter = filter;
                self.shelf_page = 1;
                self.sort_popover_open = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleSortPopover => {
                self.sort_popover_open = !self.sort_popover_open;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetShelfSort(sort) => {
                self.shelf_sort = sort;
                self.shelf_page = 1;
                self.sort_popover_open = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ShelfPage(delta) => {
                self.shelf_page = (self.shelf_page as i32 + delta).max(1) as usize;
                self.sort_popover_open = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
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
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::FocusSearch => {
                let title = i18n::text("eink_search_title");
                self.search_input
                    .open_ime(&mut self.ime, SearchFieldTarget::Catalog, &title, false);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ClearSearch => {
                self.search_input.clear();
                self.ime.input.clear();
                self.core.online_search = None;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ImeKey(ka) => {
                let dict = bundled_dictionary_in(Some(&self.core.config.data_dir));
                let is_submit = matches!(ka, KeyboardAction::Submit);
                let _ = self.search_input.apply_ime_action(&mut self.ime, dict, &ka);
                if is_submit
                    && self.backend.is_online_capable()
                    && !self.search_input.text().trim().is_empty()
                {
                    let _ = self.backend.send(BackendCommand::SearchCatalog {
                        query: self.search_input.text().trim().to_owned(),
                    });
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::OpenDetail(comic_id) => {
                self.sort_popover_open = false;
                self.ime.close();
                self.search_input.set_focused(false);
                self.ensure_cover_loaded(&comic_id);
                if self.backend.is_online_capable() {
                    let _ = self.backend.send(BackendCommand::LoadDetail {
                        comic_id: comic_id.clone(),
                    });
                }
                self.selected_comic_id = Some(comic_id);
                self.detail_episode_page = 1;
                self.screen = Screen::Detail;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::DetailEpisodePage(delta) => {
                self.detail_episode_page = (self.detail_episode_page as i32 + delta).max(1) as usize;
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
                self.open_reader_session(&comic_id, episode_index);
                ctx.request_refresh(RefreshIntent::UiNormal);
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
                if self.unified_reader.panel.active_tab != ReaderPanelTab::None {
                    self.unified_reader.panel.active_tab = ReaderPanelTab::None;
                    self.reader_overlay = ReaderOverlay::None;
                } else {
                    let next = !self.unified_reader.chrome_visible();
                    self.unified_reader.set_chrome_visible(next);
                    self.reader_chrome_visible = next;
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ReaderSetOverlay(overlay) => {
                self.reader_overlay = overlay;
                match overlay {
                    ReaderOverlay::None => {
                        self.unified_reader.panel.active_tab = ReaderPanelTab::None;
                    }
                    ReaderOverlay::Episodes => {
                        self.reader_episode_page = 1;
                        self.unified_reader.set_chrome_visible(true);
                        self.unified_reader.panel.active_tab = ReaderPanelTab::Toc;
                        self.unified_reader.panel.toc_page = 0;
                    }
                    ReaderOverlay::Settings => {
                        self.unified_reader.set_chrome_visible(true);
                        self.unified_reader.panel.active_tab = ReaderPanelTab::ModeSettings;
                    }
                    ReaderOverlay::Frontlight | ReaderOverlay::RefreshPolicy => {
                        self.unified_reader.set_chrome_visible(true);
                        self.unified_reader.panel.active_tab = ReaderPanelTab::Display;
                    }
                }
                self.reader_chrome_visible = self.unified_reader.chrome_visible();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ReaderSelectEpisode(ep_idx) => {
                if let Some(comic_id) = self.reader.as_ref().map(|r| r.comic_id.clone()) {
                    self.open_reader_session(&comic_id, Some(ep_idx));
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ReaderEpisodePage(delta) => {
                self.reader_episode_page = (self.reader_episode_page as i32 + delta).max(1) as usize;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetReadingMode(mode) => {
                self.core.prefs.reading_mode = mode;
                if mode == ReadingMode::RightToLeft {
                    self.core.prefs.direction = PageDirection::RightToLeft;
                } else if mode == ReadingMode::LeftToRight {
                    self.core.prefs.direction = PageDirection::LeftToRight;
                }
                self.reader_ctrl.set_mode(mode);
                self.core.save_preferences();
                self.refresh_current_reader_page();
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
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetZoom(pct) => {
                let factor = (f32::from(pct) / 100.0).clamp(1.0, 3.0);
                let (cw, ch) = self.core.surface_geom.canvas_size();
                self.reader_ctrl.zoom_pan.set_zoom(factor, cw, ch);
                self.refresh_current_reader_page();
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
                ctx.request_refresh(RefreshIntent::UiNormal);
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
                if self.backend.is_online_capable() {
                    let _ = self.backend.send(BackendCommand::SyncShelf);
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SignOut => {
                let _ = self.backend.send(BackendCommand::SignOut);
                self.core.signed_in = false;
                self.core.account_name = i18n::text("eink_acct_guest");
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleSleepCover => {
                self.core.prefs.sleep_cover_enabled = !self.core.prefs.sleep_cover_enabled;
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ClearImageCache => {
                self.pipeline.clear_all();
                self.show_toast(i18n::text("eink_acct_cache_cleared"), ctx);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::WarmVisibleCovers => {
                if self.prewarm_shelf_covers() > 0 {
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            BiliAction::FlushReadingProgress => {
                self.flush_reading_progress();
            }
            BiliAction::EnterSleepCover => {
                self.flush_reading_progress();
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
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            BiliAction::SyncGeometry(geom) => {
                self.sync_surface_geometry(geom);
                ctx.request_refresh(RefreshIntent::CleanFlash);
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
                ctx.quit();
            }
            BiliAction::Noop => {}
        }
    }

    fn view(&self, ui: &mut Ui<'_, BiliAction>) {
        match self.screen {
            Screen::Shelf => self.render_shelf(ui),
            Screen::Explore => self.render_explore(ui),
            Screen::Search => self.render_search(ui),
            Screen::Detail => self.render_detail(ui),
            Screen::Reader => self.render_reader(ui),
            Screen::Downloads => self.render_downloads(ui),
            Screen::Account => self.render_account(ui),
            Screen::Sleep => self.render_sleep(ui),
        }
    }

    fn on_gesture(&mut self, gesture: Gesture, ctx: &mut AppContext<BiliAction>) {
        if self.screen == Screen::Shelf && self.sort_popover_open {
            self.sort_popover_open = false;
            ctx.request_refresh(RefreshIntent::UiNormal);
            return;
        }
        if self.screen == Screen::Sleep && matches!(gesture, Gesture::Tap { .. }) {
            self.screen = self.return_screen;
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

        if self.unified_reader.panel.active_tab != ReaderPanelTab::None {
            if matches!(gesture, Gesture::Tap { .. }) {
                self.unified_reader.panel.active_tab = ReaderPanelTab::None;
                self.reader_overlay = ReaderOverlay::None;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            return;
        }

        // If reader chrome is open, tapping anywhere outside controls dismisses chrome first.
        if self.unified_reader.chrome_visible() && matches!(gesture, Gesture::Tap { .. }) {
            self.unified_reader.set_chrome_visible(false);
            self.reader_chrome_visible = false;
            ctx.request_refresh(RefreshIntent::UiNormal);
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
                self.core.apply_detail(detail);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BackendEvent::EpisodeIndexReady {
                episode_id,
                total_pages,
                ..
            } => {
                if let Some(session) = self.reader.as_mut()
                    && session.episode_id == episode_id
                {
                    session.total_pages = total_pages.max(1);
                    if session.page_paths.len() < session.total_pages {
                        session.page_paths.resize(session.total_pages, None);
                    }
                    let (cw, ch) = self.core.surface_geom.canvas_size();
                    self.reader_ctrl.set_pages(&vec![(cw, ch); session.total_pages]);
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
                    ctx.request_refresh(RefreshIntent::PageTurn { swipe: None });
                }
            }
            BackendEvent::CoverDownloaded { comic_id, path } => {
                self.core.cover_paths.insert(comic_id.clone(), path.clone());
                let _ = self.pipeline.load_or_get_cover(&comic_id, &path);
                ctx.request_refresh(RefreshIntent::UiNormal);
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

fn progress_badge(comic: &Comic, downloaded: bool) -> String {
    let dl = if downloaded {
        i18n::text("eink_badge_dl")
    } else {
        String::new()
    };
    let ch = i18n::format("eink_badge_ch", &[("count", comic.chapter_count.to_string())]);
    if comic.finished && comic.progress >= 100 {
        format!("{}{dl}", i18n::text("eink_badge_done"))
    } else if comic.progress > 0 {
        format!("{}% · {ch}{dl}", comic.progress)
    } else {
        format!("{} · {ch}{dl}", i18n::text("eink_badge_unread"))
    }
}
