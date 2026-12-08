//! Complete zero-Slint `EinkApp` implementation for BiliComics on Kindle Scribe
//! (KSC, 930x1240 / 1860x2480) and Kindle Paperwhite 6 (KPW6, 632x840 / 1272x1696).

use std::path::PathBuf;

use kindle_eink_ui::{
    AdmissionPolicy, Align, AppContext, BoxStyle, CatalogEntry, Edges, EinkApp, Gesture, Gray,
    GrayImageRef, IconId, ImageFit, Justify, KeyboardAction, LayoutStyle, PopoverItem, PressStyle,
    RefreshIntent, Size, SurfaceClass, SurfaceGeometry, TextAlign, TextInputState, TextStyle, Ui,
    action_button, bottom_nav, catalog_shell, cover_card, empty_state, filter_chip,
    frontlight_panel, icon_button, page_bar, page_header, popover_menu, reader_header,
    reader_toolbar, refresh_policy_panel, segmented_control, sleep_screen, tab_strip, text_input,
    toast, toggle_row, touch_keyboard,
};
use kindle_hw::refresh::SwipeDirection;
use kindle_hw::refresh_policy::RefreshPreset;
use kindle_ime::ImeController;

use crate::domain::Comic;
use crate::eink_ui::imaging::{
    MangaImagePipeline, next_image_generation, render_qr_image, synthetic_manga_page,
};
use crate::eink_ui::state::{
    AppConfig, CoreState, ExploreTab, ReaderOverlay, ReaderSession, Screen, ShelfFilter, ShelfSort,
};
use crate::input::bundled_dictionary;
use crate::reader::{FitMode, PageDirection, SpatialDither};
use crate::store::DownloadStatus;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchFieldTarget {
    Catalog,
}

/// All user and lifecycle actions handled by [`BiliEinkApp`].
#[derive(Clone, Debug, Eq, PartialEq)]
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
    ReaderNextPage,
    ReaderPrevPage,
    ReaderToggleChrome,
    ReaderSetOverlay(ReaderOverlay),
    ReaderSelectEpisode(usize),
    ReaderEpisodePage(i32),
    SetPageDirection(PageDirection),
    SetFitMode(FitMode),
    SetSpatialDither(SpatialDither),
    SetBrightness(u8),
    SetWarmth(u8),
    SetFrontlightPreset(u8, u8),
    SetRefreshPreset(RefreshPreset),
    SetFullRefreshEvery(u32),
    ManualCleanFlash,
    ToggleDownloadPause(String),
    CancelDownload(String),
    DownloadsPage(i32),
    RefreshQr,
    ToggleSleepCover,
    ClearImageCache,
    WarmVisibleCovers,
    FlushReadingProgress,
    EnterSleepCover,
    ExitSleepCover,
    SyncGeometry(SurfaceGeometry),
    DismissToast,
    Quit,
    Noop,
}

/// Zero-Slint native E-ink manga application implementing [`EinkApp`].
pub struct BiliEinkApp {
    pub core: CoreState,
    pub pipeline: MangaImagePipeline,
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
        let core = CoreState::load(config, surface_geom);
        let search_input = TextInputState::new("Search manga, author, genre")
            .with_policy(AdmissionPolicy::search_query(64, 32));
        let selected_comic_id = core.comics.first().map(|c| c.id.clone());
        // Defer QR code rasterization until entering Screen::Account so
        // first-screen Shelf startup never pays QR encoding overhead.
        let qr_image = None;

        let cover_thumb_dir = core.config.data_dir.join("cover-thumbs");
        let mut app = Self {
            core,
            pipeline: MangaImagePipeline::new(12).with_cover_thumb_dir(cover_thumb_dir),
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
            reader_chrome_visible: false,
            reader_overlay: ReaderOverlay::None,
            reader_episode_page: 1,
            downloads_page: 1,
            qr_image,
            anchor_dirty: false,
            toast_message: None,
        };

        // On Frame #1 only load already-cached pre-resized `.g8` thumbnails
        // from disk; uncached PNG covers decode post-Frame-1 via WarmVisibleCovers.
        app.prewarm_cached_shelf_covers();
        app.apply_initial_screen(initial_screen);
        app
    }

    fn apply_initial_screen(&mut self, target: Screen) {
        match target {
            Screen::Shelf => self.screen = Screen::Shelf,
            Screen::Explore => self.screen = Screen::Explore,
            Screen::Search => {
                self.screen = Screen::Search;
                self.search_input.open_ime(
                    &mut self.ime,
                    SearchFieldTarget::Catalog,
                    "Search Manga",
                    false,
                );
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
                self.ensure_qr_image();
                self.screen = Screen::Account;
            }
            Screen::Sleep => self.screen = Screen::Sleep,
        }
    }

    fn ensure_qr_image(&mut self) {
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
            self.pipeline.clear_pages();
            self.refresh_current_reader_page();
        }
    }

    /// Load only pre-resized `.g8` cached shelf covers without PNG decoding.
    pub fn prewarm_cached_shelf_covers(&mut self) {
        let (max_w, max_h) = if self.core.config.device.is_scribe() {
            (360, 480)
        } else {
            (280, 360)
        };
        let ids: Vec<String> = self
            .core
            .comics
            .iter()
            .take(8)
            .map(|c| c.id.clone())
            .collect();
        for id in ids {
            if let Some(path) = self.core.cover_paths.get(&id).cloned() {
                let _ = self.pipeline.load_cached_cover_only(&id, &path, max_w, max_h);
            }
        }
    }

    pub fn prewarm_shelf_covers(&mut self) -> usize {
        let before = self.pipeline.cached_cover_count();
        let max_w = if self.core.config.device.is_scribe() {
            360
        } else {
            280
        };
        let max_h = if self.core.config.device.is_scribe() {
            480
        } else {
            360
        };
        let ids: Vec<String> = self
            .core
            .comics
            .iter()
            .take(8)
            .map(|c| c.id.clone())
            .collect();
        for id in ids {
            if let Some(path) = self.core.cover_paths.get(&id).cloned() {
                let _ = self.pipeline.load_or_get_cover(&id, &path, max_w, max_h);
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
            let (mw, mh) = if self.core.config.device.is_scribe() {
                (360, 480)
            } else {
                (280, 360)
            };
            let _ = self.pipeline.load_or_get_cover(comic_id, &path, mw, mh);
        }
    }

    pub fn open_reader_session(&mut self, comic_id: &str, episode_index: Option<usize>) {
        if let Some(session) = self.core.build_reader_session(comic_id, episode_index) {
            self.selected_comic_id = Some(comic_id.to_owned());
            self.reader = Some(session);
            self.screen = Screen::Reader;
            self.reader_chrome_visible = false;
            self.reader_overlay = ReaderOverlay::None;
            self.refresh_current_reader_page();
            self.prewarm_adjacent_pages();
        }
    }

    fn refresh_current_reader_page(&mut self) {
        let Some(session) = self.reader.as_ref() else {
            return;
        };
        let geom = self.core.surface_geom;
        let path = session.page_paths.get(session.page_index).map(PathBuf::as_path);
        let img = self.pipeline.load_or_get_page(
            &session.episode_id,
            session.page_index,
            path,
            geom.fb_width,
            geom.fb_height,
            geom.rotation,
            geom.inverted_gray8,
            self.core.prefs.fit,
            self.core.prefs.dither,
        );
        self.current_page_image = Some(img);
    }

    /// Pre-encode adjacent pages (+1, +2) into physical framebuffer layout so
    /// subsequent manga page turns hit memory immediately (< 3ms scanout).
    pub fn prewarm_adjacent_pages(&mut self) {
        let Some(session) = self.reader.as_ref().cloned() else {
            return;
        };
        let geom = self.core.surface_geom;
        for delta in [1usize, 2] {
            let next_idx = session.page_index + delta;
            if next_idx < session.total_pages {
                let path = session.page_paths.get(next_idx).map(PathBuf::as_path);
                let _ = self.pipeline.load_or_get_page(
                    &session.episode_id,
                    next_idx,
                    path,
                    geom.fb_width,
                    geom.fb_height,
                    geom.rotation,
                    geom.inverted_gray8,
                    self.core.prefs.fit,
                    self.core.prefs.dither,
                );
            }
        }
    }

    fn step_reader_page(&mut self, forward: bool, swipe: Option<SwipeDirection>) -> RefreshIntent {
        let mut changed = false;
        if let Some(session) = self.reader.as_mut() {
            if forward {
                if session.page_index + 1 < session.total_pages {
                    session.page_index += 1;
                    changed = true;
                } else {
                    self.toast_message = Some("End of episode".to_owned());
                }
            } else if session.page_index > 0 {
                session.page_index -= 1;
                changed = true;
            } else {
                self.toast_message = Some("First page".to_owned());
            }
        }
        if changed {
            self.toast_message = None;
            self.refresh_current_reader_page();
            // Defer SQLite anchor persistence off the synchronous page-turn
            // critical path; flushed on exit/sleep/navigation/drop.
            self.anchor_dirty = true;
            RefreshIntent::PageTurn { swipe }
        } else {
            RefreshIntent::UiNormal
        }
    }

    pub fn flush_reading_progress(&mut self) {
        if self.anchor_dirty {
            self.anchor_dirty = false;
            if let Some(session) = self.reader.as_ref().cloned() {
                self.core.save_reading_anchor(&session);
            }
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
                format!("BiliComics · {} · p.{}", session.episode_title, session.page_index + 1),
                cover,
            );
        }
        if let Some(comic) = self.core.comics.first() {
            return (
                comic.title.clone(),
                "BiliComics · Sleeping".to_owned(),
                self.cover_for(&comic.id),
            );
        }
        (
            "BiliComics".to_owned(),
            "Sleeping".to_owned(),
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

        ui.zstack(LayoutStyle::fill(), |ui| {
            ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
                page_header(
                    ui,
                    "BiliComics",
                    Some((IconId::Sliders, BiliAction::ToggleSortPopover)),
                    Some((IconId::Search, BiliAction::Navigate(Screen::Search))),
                );

                // Filter chips strip.
                ui.hstack(
                    LayoutStyle::fill_width()
                        .with_padding(Edges::vh(t.gap_sm, t.margin))
                        .with_gap(t.gap_sm)
                        .with_align(Align::Center),
                    |ui| {
                        filter_chip(
                            ui,
                            "All",
                            self.shelf_filter == ShelfFilter::All,
                            BiliAction::SetShelfFilter(ShelfFilter::All),
                        );
                        filter_chip(
                            ui,
                            "Reading",
                            self.shelf_filter == ShelfFilter::Reading,
                            BiliAction::SetShelfFilter(ShelfFilter::Reading),
                        );
                        filter_chip(
                            ui,
                            "Saved",
                            self.shelf_filter == ShelfFilter::Downloaded,
                            BiliAction::SetShelfFilter(ShelfFilter::Downloaded),
                        );
                        filter_chip(
                            ui,
                            "Fav",
                            self.shelf_filter == ShelfFilter::Favorites,
                            BiliAction::SetShelfFilter(ShelfFilter::Favorites),
                        );
                    },
                );

                // Responsive manga cover grid (4-col KSC / 3-col KPW6).
                if visible.is_empty() {
                    empty_state(
                        ui,
                        IconId::Book,
                        "No Manga Found",
                        Some("Switch filters or explore catalog titles."),
                        Some(("Show All", BiliAction::SetShelfFilter(ShelfFilter::All))),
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
                ui.vstack(
                    LayoutStyle::fill()
                        .with_padding(Edges::new(t.header_height + 6, t.margin, 0, t.margin))
                        .with_align(Align::Start),
                    |ui| {
                        popover_menu(
                            ui,
                            Some("Sort Shelf"),
                            &[
                                PopoverItem::new("Recent", BiliAction::SetShelfSort(ShelfSort::Recent))
                                    .with_checked(self.shelf_sort == ShelfSort::Recent),
                                PopoverItem::new("Title", BiliAction::SetShelfSort(ShelfSort::Title))
                                    .with_checked(self.shelf_sort == ShelfSort::Title),
                                PopoverItem::new(
                                    "Progress",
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

        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                "Explore",
                None,
                Some((IconId::Search, BiliAction::Navigate(Screen::Search))),
            );
            tab_strip(
                ui,
                &[
                    ("All", BiliAction::SetExploreTab(ExploreTab::All)),
                    ("Hot", BiliAction::SetExploreTab(ExploreTab::Hot)),
                    ("Done", BiliAction::SetExploreTab(ExploreTab::Completed)),
                    ("New", BiliAction::SetExploreTab(ExploreTab::New)),
                ],
                tab_idx,
            );
            if visible.is_empty() {
                empty_state(
                    ui,
                    IconId::Search,
                    "Explore Catalog Empty",
                    Some("Connect online or enable demo fixtures to browse rankings."),
                    None,
                );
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
                            let chapters = format!("{} ch", comic.chapter_count);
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
        let dict = bundled_dictionary();
        let results = self.core.search_comics(self.search_input.text());
        let max_rows = if self.ime.is_open() {
            if t.scribe { 5 } else { 3 }
        } else if t.scribe {
            10
        } else {
            7
        };

        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                "Search",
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
                    empty_state(
                        ui,
                        IconId::Search,
                        "No Matching Manga",
                        Some("Try another title, author, or Pinyin keyword."),
                        Some(("Clear Search", BiliAction::ClearSearch)),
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
                                        let ch = format!("{} ch", comic.chapter_count);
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

        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                &comic.title,
                Some((IconId::Back, BiliAction::Navigate(Screen::Shelf))),
                Some((IconId::Bookmark, BiliAction::ToggleFavorite(comic.id.clone()))),
            );

            // Top summary panel: Cover + Metadata + Primary Actions.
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
                                let meta = format!(
                                    "{} · {} · {} ch",
                                    comic.author, comic.genre, comic.chapter_count
                                );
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
                                        let read_label = if comic.progress > 0 {
                                            "Continue"
                                        } else {
                                            "Read"
                                        };
                                        action_button(
                                            ui,
                                            read_label,
                                            Some(IconId::Book),
                                            true,
                                            true,
                                            Some(BiliAction::OpenReader {
                                                comic_id: comic.id.clone(),
                                                episode_index: None,
                                            }),
                                        );
                                        let fav_label = if comic.favorite { "Saved" } else { "Fav" };
                                        action_button(
                                            ui,
                                            fav_label,
                                            Some(IconId::Bookmark),
                                            false,
                                            true,
                                            Some(BiliAction::ToggleFavorite(comic.id.clone())),
                                        );
                                        action_button(
                                            ui,
                                            "DL",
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

            // Episode list rows.
            ui.vstack(LayoutStyle::fill(), |ui| {
                let row_h = t.row_height.max(t.touch);
                for (offset, ep) in visible_eps.iter().enumerate() {
                    let abs_idx = start + offset;
                    let is_current = comic.last_episode_id.as_deref() == Some(ep.id.as_str());
                    let ep_title = if ep.title.is_empty() {
                        format!("Episode {}", ep.short_title)
                    } else {
                        ep.title.clone()
                    };
                    let status = if is_current {
                        "Current"
                    } else if ep.read {
                        "Read"
                    } else {
                        "Unread"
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

        let page_img = self.current_page_image.clone().unwrap_or_else(|| {
            let geom = self.core.surface_geom;
            synthetic_manga_page(
                geom.fb_width,
                geom.fb_height,
                geom.rotation,
                geom.inverted_gray8,
                session.page_index,
                self.core.prefs.dither,
            )
        });

        let bookmarked = self
            .core
            .comics
            .iter()
            .find(|c| c.id == session.comic_id)
            .is_some_and(|c| c.favorite);
        let progress_ratio = if session.total_pages <= 1 {
            1.0
        } else {
            (session.page_index as f32) / ((session.total_pages - 1) as f32)
        };
        let page_label = format!("{} / {}", session.page_index + 1, session.total_pages);
        let subtitle = format!("{} · {}", session.episode_title, page_label);

        // Unified ZStack: full-screen manga page at bottom, optional chrome or sub-panels on top.
        ui.zstack(LayoutStyle::fill(), |ui| {
            // Bottom layer: full-screen pre-encoded PhotoRaw manga page.
            ui.image(page_img, ImageFit::Stretch, LayoutStyle::fill());

            match self.reader_overlay {
                ReaderOverlay::None => {
                    if self.reader_chrome_visible {
                        ui.vstack(
                            LayoutStyle::fill().with_justify(Justify::SpaceBetween),
                            |ui| {
                                reader_header(
                                    ui,
                                    &session.comic_title,
                                    Some(&subtitle),
                                    BiliAction::Navigate(Screen::Detail),
                                    Some((
                                        bookmarked,
                                        BiliAction::ToggleFavorite(session.comic_id.clone()),
                                    )),
                                    Some(BiliAction::ReaderSetOverlay(ReaderOverlay::Settings)),
                                );
                                // Center spacer keeps middle manga artwork 100% untouched.
                                ui.spacer(Size::Fixed(1), Size::Flex(1));
                                reader_toolbar(
                                    ui,
                                    &[
                                        (
                                            IconId::Toc,
                                            "Ep",
                                            false,
                                            BiliAction::ReaderSetOverlay(ReaderOverlay::Episodes),
                                        ),
                                        (
                                            IconId::Sliders,
                                            "Read",
                                            false,
                                            BiliAction::ReaderSetOverlay(ReaderOverlay::Settings),
                                        ),
                                        (
                                            IconId::Light,
                                            "Light",
                                            false,
                                            BiliAction::ReaderSetOverlay(ReaderOverlay::Frontlight),
                                        ),
                                        (
                                            IconId::Refresh,
                                            "E-Ink",
                                            false,
                                            BiliAction::ReaderSetOverlay(
                                                ReaderOverlay::RefreshPolicy,
                                            ),
                                        ),
                                    ],
                                    progress_ratio,
                                    &page_label,
                                );
                            },
                        );
                    }
                }
                ReaderOverlay::Episodes => {
                    let episodes = self
                        .core
                        .detail_for(&session.comic_id)
                        .map(|d| d.episodes)
                        .unwrap_or_default();
                    let per_page = if t.scribe { 10 } else { 7 };
                    let total_pages = episodes.len().div_ceil(per_page).max(1);
                    let cur_page = self.reader_episode_page.clamp(1, total_pages);
                    let start = (cur_page - 1) * per_page;
                    let slice = &episodes[start..episodes.len().min(start + per_page)];
                    let owned_titles: Vec<(String, String, bool, usize)> = slice
                        .iter()
                        .enumerate()
                        .map(|(off, ep)| {
                            let idx = start + off;
                            let title = if ep.title.is_empty() {
                                format!("Episode {}", ep.short_title)
                            } else {
                                ep.title.clone()
                            };
                            let meta = if idx == session.episode_index {
                                "Now".to_owned()
                            } else if ep.read {
                                "Read".to_owned()
                            } else {
                                format!("#{}", ep.short_title)
                            };
                            (title, meta, idx == session.episode_index, idx)
                        })
                        .collect();
                    let entries: Vec<CatalogEntry<'_, BiliAction>> = owned_titles
                        .iter()
                        .map(|(title, meta, current, idx)| CatalogEntry {
                            title: title.as_str(),
                            meta: Some(meta.as_str()),
                            current: *current,
                            action: BiliAction::ReaderSelectEpisode(*idx),
                        })
                        .collect();
                    catalog_shell(
                        ui,
                        "Episodes",
                        &entries,
                        cur_page,
                        total_pages,
                        BiliAction::ReaderSetOverlay(ReaderOverlay::None),
                        (cur_page > 1).then_some(BiliAction::ReaderEpisodePage(-1)),
                        (cur_page < total_pages).then_some(BiliAction::ReaderEpisodePage(1)),
                    );
                }
                ReaderOverlay::Settings => {
                    let dir_idx = match self.core.prefs.direction {
                        PageDirection::RightToLeft => 0,
                        PageDirection::LeftToRight => 1,
                    };
                    let fit_idx = match self.core.prefs.fit {
                        FitMode::Page => 0,
                        FitMode::Width => 1,
                        FitMode::Height => 2,
                        FitMode::Original => 3,
                    };
                    let dither_idx = match self.core.prefs.dither {
                        SpatialDither::Off => 0,
                        SpatialDither::Bayer8 => 1,
                        SpatialDither::FloydSteinberg => 2,
                    };
                    ui.vstack(
                        LayoutStyle::fill()
                            .with_justify(Justify::End)
                            .with_padding(Edges::all(t.gap_md)),
                        |ui| {
                            ui.panel(
                                LayoutStyle::fill_width()
                                    .with_padding(Edges::all(t.margin))
                                    .with_gap(t.gap_md),
                                BoxStyle::bordered(
                                    Some(t.palette.paper),
                                    t.palette.ink,
                                    t.popup_border,
                                ),
                                |ui| {
                                    ui.hstack(
                                        LayoutStyle::fill_width()
                                            .with_align(Align::Center)
                                            .with_justify(Justify::SpaceBetween),
                                        |ui| {
                                            ui.text(
                                                "Reading Settings",
                                                TextStyle::new(t.heading_size, t.palette.ink)
                                                    .with_bold(true),
                                            );
                                            icon_button(
                                                ui,
                                                IconId::Close,
                                                false,
                                                BiliAction::ReaderSetOverlay(ReaderOverlay::None),
                                            );
                                        },
                                    );
                                    ui.text(
                                        "Direction",
                                        TextStyle::new(t.caption_size, t.palette.secondary),
                                    );
                                    segmented_control(
                                        ui,
                                        &[
                                            (
                                                "RTL (Manga)",
                                                BiliAction::SetPageDirection(
                                                    PageDirection::RightToLeft,
                                                ),
                                            ),
                                            (
                                                "LTR",
                                                BiliAction::SetPageDirection(
                                                    PageDirection::LeftToRight,
                                                ),
                                            ),
                                        ],
                                        dir_idx,
                                    );
                                    ui.text(
                                        "Fit Mode",
                                        TextStyle::new(t.caption_size, t.palette.secondary),
                                    );
                                    segmented_control(
                                        ui,
                                        &[
                                            ("Page", BiliAction::SetFitMode(FitMode::Page)),
                                            ("Width", BiliAction::SetFitMode(FitMode::Width)),
                                            ("Height", BiliAction::SetFitMode(FitMode::Height)),
                                            ("Orig", BiliAction::SetFitMode(FitMode::Original)),
                                        ],
                                        fit_idx,
                                    );
                                    ui.text(
                                        "Spatial Dither",
                                        TextStyle::new(t.caption_size, t.palette.secondary),
                                    );
                                    segmented_control(
                                        ui,
                                        &[
                                            ("Off", BiliAction::SetSpatialDither(SpatialDither::Off)),
                                            (
                                                "Bayer8",
                                                BiliAction::SetSpatialDither(SpatialDither::Bayer8),
                                            ),
                                            (
                                                "Floyd-S",
                                                BiliAction::SetSpatialDither(
                                                    SpatialDither::FloydSteinberg,
                                                ),
                                            ),
                                        ],
                                        dither_idx,
                                    );
                                },
                            );
                        },
                    );
                }
                ReaderOverlay::Frontlight => {
                    ui.vstack(
                        LayoutStyle::fill()
                            .with_justify(Justify::End)
                            .with_padding(Edges::all(t.gap_md)),
                        |ui| {
                            frontlight_panel(
                                ui,
                                self.core.frontlight.brightness(),
                                self.core.frontlight.warmth(),
                                self.core.frontlight.capabilities().warmth,
                                BiliAction::SetBrightness,
                                BiliAction::SetWarmth,
                                BiliAction::SetFrontlightPreset,
                                Some(BiliAction::ReaderSetOverlay(ReaderOverlay::None)),
                            );
                        },
                    );
                }
                ReaderOverlay::RefreshPolicy => {
                    ui.vstack(
                        LayoutStyle::fill()
                            .with_justify(Justify::End)
                            .with_padding(Edges::all(t.gap_md)),
                        |ui| {
                            refresh_policy_panel(
                                ui,
                                self.core.prefs.refresh_preset,
                                self.core.prefs.full_refresh_every,
                                BiliAction::SetRefreshPreset,
                                BiliAction::SetFullRefreshEvery,
                                Some(BiliAction::ManualCleanFlash),
                                Some(BiliAction::ReaderSetOverlay(ReaderOverlay::None)),
                            );
                        },
                    );
                }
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

    fn render_downloads(&self, ui: &mut Ui<'_, BiliAction>) {
        let t = *ui.theme();
        let per_page = if t.scribe { 8 } else { 5 };
        let total_pages = self.core.downloads.len().div_ceil(per_page).max(1);
        let cur_page = self.downloads_page.clamp(1, total_pages);
        let start = (cur_page - 1) * per_page;
        let visible =
            &self.core.downloads[start..self.core.downloads.len().min(start + per_page)];

        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                "Downloads",
                None,
                Some((IconId::Trash, BiliAction::ClearImageCache)),
            );
            ui.vstack(LayoutStyle::fill(), |ui| {
                if visible.is_empty() {
                    empty_state(
                        ui,
                        IconId::Download,
                        "No Downloads Queued",
                        Some("Open any manga detail page to download episodes for offline reading."),
                        Some(("Go to Shelf", BiliAction::Navigate(Screen::Shelf))),
                    );
                } else {
                    let row_h = (t.row_height + 16).max(t.touch + 12);
                    for rec in visible {
                        let status_label = match rec.status {
                            DownloadStatus::Completed => "Done",
                            DownloadStatus::Running => "Active",
                            DownloadStatus::Queued => "Queued",
                            DownloadStatus::Paused => "Paused",
                            DownloadStatus::Failed => "Failed",
                            DownloadStatus::Cancelled => "Canceled",
                        };
                        let detail_line = format!(
                            "{} · {}/{} p · {}",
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
                                            let toggle_label = if rec.status == DownloadStatus::Paused {
                                                "Resume"
                                            } else {
                                                "Pause"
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
        let device_meta = format!(
            "{} · Cache {:.1} MB · Pages {}",
            self.core.config.device.name(),
            cache_mb,
            self.pipeline.cached_page_count()
        );

        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                "Account",
                None,
                Some((IconId::Power, BiliAction::Quit)),
            );

            ui.vstack(
                LayoutStyle::fill()
                    .with_padding(Edges::vh(t.gap_md, t.margin))
                    .with_gap(t.gap_md),
                |ui| {
                    // Account identity & QR login panel.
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
                                                    "Refresh QR",
                                                    Some(IconId::Refresh),
                                                    true,
                                                    true,
                                                    Some(BiliAction::RefreshQr),
                                                );
                                                action_button(
                                                    ui,
                                                    "Sleep Cover",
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

                    // Device & cache settings.
                    toggle_row(
                        ui,
                        "Sleep Cover",
                        Some("Show active manga cover when Kindle enters sleep"),
                        self.core.prefs.sleep_cover_enabled,
                        BiliAction::ToggleSleepCover,
                    );
                    // Clean vertical separation so action buttons get crisp binary DU tiles.
                    ui.spacer(Size::Fixed(1), Size::Fixed(if t.scribe { 36 } else { 32 }));
                    ui.hstack(
                        LayoutStyle::fill_width()
                            .with_justify(Justify::SpaceBetween)
                            .with_gap(t.gap_sm),
                        |ui| {
                            action_button(
                                ui,
                                "Clear Page Cache",
                                Some(IconId::Trash),
                                false,
                                true,
                                Some(BiliAction::ClearImageCache),
                            );
                            action_button(
                                ui,
                                "Exit App",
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
        bottom_nav(
            ui,
            &[
                (IconId::Book, "Shelf", BiliAction::Navigate(Screen::Shelf)),
                (IconId::Search, "Explore", BiliAction::Navigate(Screen::Explore)),
                (
                    IconId::Download,
                    "Queue",
                    BiliAction::Navigate(Screen::Downloads),
                ),
                (
                    IconId::Settings,
                    "Account",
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
                    self.ensure_qr_image();
                }
                if target == Screen::Search {
                    self.search_input.open_ime(
                        &mut self.ime,
                        SearchFieldTarget::Catalog,
                        "Search Manga",
                        false,
                    );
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
                let next = (self.shelf_page as i32 + delta).max(1) as usize;
                self.shelf_page = next;
                self.sort_popover_open = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetExploreTab(tab) => {
                self.explore_tab = tab;
                self.explore_page = 1;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ExplorePage(delta) => {
                self.explore_page = (self.explore_page as i32 + delta).max(1) as usize;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::FocusSearch => {
                self.search_input.open_ime(
                    &mut self.ime,
                    SearchFieldTarget::Catalog,
                    "Search Manga",
                    false,
                );
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ClearSearch => {
                self.search_input.clear();
                self.ime.input.clear();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ImeKey(ka) => {
                let dict = bundled_dictionary();
                let _ = self.search_input.apply_ime_action(&mut self.ime, dict, &ka);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::OpenDetail(comic_id) => {
                self.sort_popover_open = false;
                self.ime.close();
                self.search_input.set_focused(false);
                self.ensure_cover_loaded(&comic_id);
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
                let _ = self.core.toggle_favorite(&comic_id);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::DownloadComic(comic_id) => {
                if let Some(detail) = self.core.detail_for(&comic_id)
                    && let Some(ep) = detail.episodes.first()
                {
                    let _ = self.core.queue_episode_download(&detail.comic, ep);
                    self.toast_message = Some(format!("Queued {}", ep.title));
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
            BiliAction::ReaderNextPage => {
                // Tap turns skip hardware swipe animation (saves ~68 ms in Normal GC16);
                // physical swipe gestures still pass explicit SwipeDirection in on_gesture.
                let intent = self.step_reader_page(true, None);
                ctx.request_refresh(intent);
            }
            BiliAction::ReaderPrevPage => {
                let intent = self.step_reader_page(false, None);
                ctx.request_refresh(intent);
            }
            BiliAction::ReaderToggleChrome => {
                if self.reader_overlay != ReaderOverlay::None {
                    self.reader_overlay = ReaderOverlay::None;
                } else {
                    self.reader_chrome_visible = !self.reader_chrome_visible;
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ReaderSetOverlay(overlay) => {
                self.reader_overlay = overlay;
                if overlay == ReaderOverlay::Episodes {
                    self.reader_episode_page = 1;
                }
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
            BiliAction::SetPageDirection(dir) => {
                self.core.prefs.direction = dir;
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetFitMode(fit) => {
                self.core.prefs.fit = fit;
                self.core.save_preferences();
                self.refresh_current_reader_page();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetSpatialDither(dither) => {
                self.core.prefs.dither = dither;
                self.core.save_preferences();
                self.refresh_current_reader_page();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetBrightness(level) => {
                self.core.prefs.brightness = self.core.frontlight.set_brightness(level);
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetWarmth(level) => {
                self.core.prefs.warmth = self.core.frontlight.set_warmth(level);
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetFrontlightPreset(b, w) => {
                self.core.prefs.brightness = self.core.frontlight.set_brightness(b);
                self.core.prefs.warmth = self.core.frontlight.set_warmth(w);
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetRefreshPreset(preset) => {
                self.core.prefs.refresh_preset = preset;
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::SetFullRefreshEvery(n) => {
                self.core.prefs.full_refresh_every = n.min(20);
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ManualCleanFlash => {
                self.reader_overlay = ReaderOverlay::None;
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            BiliAction::ToggleDownloadPause(task_id) => {
                self.core.toggle_download_pause(&task_id);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::CancelDownload(task_id) => {
                self.core.cancel_download(&task_id);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::DownloadsPage(delta) => {
                self.downloads_page = (self.downloads_page as i32 + delta).max(1) as usize;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::RefreshQr => {
                self.core.refresh_qr_challenge();
                self.qr_image =
                    render_qr_image(&self.core.qr_payload, 5, 2, next_image_generation()).ok();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ToggleSleepCover => {
                self.core.prefs.sleep_cover_enabled = !self.core.prefs.sleep_cover_enabled;
                self.core.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::ClearImageCache => {
                self.pipeline.clear_pages();
                self.toast_message = Some("Page cache cleared".to_owned());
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
            BiliAction::DismissToast => {
                self.toast_message = None;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            BiliAction::Quit => {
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
        // Tapping outside the sort popover closes it cleanly.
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
        if self.reader_overlay != ReaderOverlay::None {
            if matches!(gesture, Gesture::Tap { .. }) {
                self.reader_overlay = ReaderOverlay::None;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            return;
        }

        let rtl = self.core.prefs.direction == PageDirection::RightToLeft;
        let logical_w = ctx.theme().logical_width as i32;
        match gesture {
            Gesture::Swipe { direction, .. } => match direction {
                SwipeDirection::Left => {
                    let forward = !rtl;
                    let intent = self.step_reader_page(forward, Some(SwipeDirection::Left));
                    ctx.request_refresh(intent);
                }
                SwipeDirection::Right => {
                    let forward = rtl;
                    let intent = self.step_reader_page(forward, Some(SwipeDirection::Right));
                    ctx.request_refresh(intent);
                }
                SwipeDirection::Up | SwipeDirection::Down => {}
            },
            Gesture::Tap { x, .. } => {
                let left_zone = logical_w / 3;
                let right_zone = (logical_w * 2) / 3;
                if x >= left_zone && x <= right_zone {
                    self.reader_chrome_visible = !self.reader_chrome_visible;
                    ctx.request_refresh(RefreshIntent::UiNormal);
                } else if self.reader_chrome_visible {
                    self.reader_chrome_visible = false;
                    ctx.request_refresh(RefreshIntent::UiNormal);
                } else if x < left_zone {
                    let forward = rtl;
                    let intent = self.step_reader_page(forward, Some(SwipeDirection::Right));
                    ctx.request_refresh(intent);
                } else {
                    let forward = !rtl;
                    let intent = self.step_reader_page(forward, Some(SwipeDirection::Left));
                    ctx.request_refresh(intent);
                }
            }
            Gesture::LongPress { .. } => {
                self.reader_chrome_visible = !self.reader_chrome_visible;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
        }
    }
}

fn progress_badge(comic: &Comic, downloaded: bool) -> String {
    let dl = if downloaded { " · DL" } else { "" };
    if comic.finished && comic.progress >= 100 {
        format!("Done{dl}")
    } else if comic.progress > 0 {
        format!("{}% · {} ch{dl}", comic.progress, comic.chapter_count)
    } else {
        format!("Unread · {} ch{dl}", comic.chapter_count)
    }
}
