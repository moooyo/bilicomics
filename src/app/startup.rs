//! Background-owned startup data and bounded UI-thread attachment stages.

use super::*;
use crate::{performance::{self, Operation, Span, startup_profile}, reader::{ReaderCore, ReaderSettings}};
use std::io::{Cursor, Read};

const MAX_STARTUP_COVER_BYTES: u64 = 8 * 1024 * 1024;
const STARTUP_COVER_MEMORY: usize = 16 * 1024 * 1024;
const COVER_ATTACH_BUDGET: usize = 4 * 1024 * 1024;

/// No Slint object or callback is constructed on the preparation worker.
/// The metadata connection moves to its single UI-thread owner at attachment.
pub struct PreparedApp {
    options: AppOptions,
    data_dir: PathBuf,
    store: Store,
    client: BiliClient,
    account: String,
    preferences: Preferences,
    demo: Option<Arc<DemoData>>,
    catalog: CatalogState,
    account_ui: PreparedAccount,
    covers: VecDeque<PreparedCover>,
    cover_failed: BTreeSet<String>,
    resume_comic: Option<String>,
}

impl PreparedApp {
    pub fn starts_on_shelf(&self) -> bool {
        startup_screen(
            &self.options.initial_screen,
            &self.preferences,
            self.resume_comic.is_some(),
        ) == "shelf"
    }

    /// Collect visible Shelf text slices so the startup font coverage gate can
    /// verify every glyph is present in the compact `.rodata.startup_hot` subsets.
    pub fn shelf_visible_texts(&self) -> (Vec<&str>, Vec<&str>) {
        let mut regular = Vec::new();
        let mut bold = Vec::new();
        for comic in self.catalog.comics.iter().take(12) {
            bold.push(comic.title.as_str());
            regular.push(comic.title.as_str());
            regular.push(comic.author.as_str());
            regular.push(comic.latest_episode_title.as_str());
        }
        (regular, bold)
    }
}

/// Background-owned metadata with startup cover pixel preparation still pending.
pub struct PreparedAppMetadata {
    prepared: PreparedApp,
    pending_cover_comics: Vec<Comic>,
}

impl PreparedAppMetadata {
    pub fn starts_on_shelf(&self) -> bool {
        startup_screen(
            &self.prepared.options.initial_screen,
            &self.prepared.preferences,
            self.prepared.resume_comic.is_some(),
        ) == "shelf"
    }

    /// Hand off ready metadata immediately so the first Shelf frame renders
    /// with placeholders while cached covers decode asynchronously afterward.
    pub fn into_prepared_without_covers(self) -> PreparedApp {
        self.prepared
    }

    /// Finish on a worker after the caller's display-admission boundary.
    pub fn prepare_covers(self) -> Result<PreparedApp> {
        let Self { mut prepared, pending_cover_comics } = self;
        let cover_span = startup_span("state-covers");
        let phase = startup_profile::span("state-covers");
        let (covers, cover_failed) = prepare_covers(&prepared.data_dir, &pending_cover_comics, prepared.demo.as_deref());
        startup_profile::finish(phase, if cover_failed.is_empty() { "ok" } else { "partial" });
        finish_startup_span("state-covers", cover_span, if cover_failed.is_empty() { "success" } else { "partial" });
        prepared.covers = covers;
        prepared.cover_failed = cover_failed;
        Ok(prepared)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachStage {
    Covers,
    Catalog,
    Account,
    Downloads,
    Route,
    Views,
}

pub(super) struct PreparedCover {
    comic_id: String,
    path: PathBuf,
    pixels: slint::SharedPixelBuffer<slint::Rgb8Pixel>,
}

fn startup_screen<'a>(requested: &'a str, preferences: &Preferences, has_resume: bool) -> &'a str {
    match requested {
        "" if !preferences.onboarded => "welcome",
        "" if preferences.launch == "resume" && has_resume => "reader",
        "" | "library" => "shelf", "spread" => "reader", "settings" => "account", other => other,
    }
}

fn startup_span(stage: &'static str) -> Option<Span> {
    if !performance::enabled() { return None; }
    performance::startup(stage, &serde_json::json!({ "phase": "begin" }));
    Some(Span::start())
}

fn finish_startup_span(stage: &'static str, span: Option<Span>, outcome: &'static str) {
    if let Some(span) = span {
        let sample = span.finish();
        performance::startup(stage, &serde_json::json!({
            "phase": "end", "outcome": outcome,
            "wall_us": sample.wall_us, "cpu_us": sample.cpu_us,
        }));
    }
}

fn startup_step<T>(stage: &'static str, work: impl FnOnce() -> Result<T>) -> Result<T> {
    let span = startup_span(stage);
    let phase = startup_profile::span(stage);
    let result = work();
    startup_profile::finish(phase, if result.is_ok() { "ok" } else { "error" });
    finish_startup_span(stage, span, if result.is_ok() { "success" } else { "failed" });
    result
}

impl App {
    /// Call on a worker after the platform backend has been installed.
    pub fn prepare(options: AppOptions) -> Result<PreparedApp> {
        Self::prepare_metadata(options)?.prepare_covers()
    }

    /// Prepare metadata before startup cover pixels, retaining demo asset/header I/O.
    pub fn prepare_metadata(options: AppOptions) -> Result<PreparedAppMetadata> {
        Self::prepare_metadata_with_policy(options, false)
    }

    /// Prepare metadata on native Kindle launches, deferring catalog cache
    /// pruning and unused download-intent warmups until after first render.
    pub fn prepare_metadata_deferred(options: AppOptions) -> Result<PreparedAppMetadata> {
        Self::prepare_metadata_with_policy(options, true)
    }

    fn prepare_metadata_with_policy(options: AppOptions, defer_startup_maintenance: bool) -> Result<PreparedAppMetadata> {
        if performance::enabled() {
            performance::startup("state-prepare-context", &serde_json::json!({
                "demo": options.demo, "offline": options.offline,
            }));
        }
        let data_dir = if options.demo { options.data_dir.join("demo") } else { options.data_dir.clone() };
        startup_step("state-directory", || {
            std::fs::create_dir_all(&data_dir).context("Create the application data directory")
        })?;
        let (session, client) = startup_step("state-client", || {
            let session_file = SessionFile::new(&data_dir.join("account"));
            let phase = startup_profile::span("session_load");
            let session = if options.demo { Ok(None) } else { session_file.load() };
            startup_profile::finish(phase, match &session {
                Ok(Some(_)) => "present", Ok(None) => "absent", Err(_) => "error",
            });
            let session = session?;
            let client = if options.demo { BiliClient::offline(&data_dir)? }
                else { BiliClient::new(session.clone(), &data_dir)?.with_session_file(session_file) };
            Ok((session, client))
        })?;
        let mut store = startup_step("state-store", || Store::open(data_dir.join("state.sqlite3")))?;
        let (account, mut preferences) = startup_step("state-preferences", || {
            let account = if options.demo { "design-demo".to_owned() } else {
                session.as_ref().and_then(AuthSession::account_key).map(str::to_owned)
                    .or(store.preference::<String>("device", "last_account")?)
                    .unwrap_or_else(|| "guest".to_owned())
            };
            let preferences: Preferences = store.preference(&account, "preferences")?.unwrap_or_default();
            Ok((account, preferences))
        })?;
        if options.demo { preferences.onboarded = true; preferences.reader_guidance_seen = true; }
        let demo = if options.demo {
            Some(Arc::new(startup_step("state-demo-load", || demo::load(&data_dir))?))
        } else { None };
        if let Some(demo) = &demo {
            startup_step("state-demo-seed", || {
                store.save_comics(&account, &demo.comics)?;
                for detail in &demo.details { store.save_detail(&account, detail)?; }
                for index in &demo.indices { store.save_index(&account, index)?; }
                seed_demo_resume(&store, &account, demo)
            })?;
        }
        let defer_kindle_startup_work = defer_startup_maintenance && demo.is_none();
        let cache_maintenance_pending = if demo.is_none() && !defer_kindle_startup_work {
            let span = startup_span("state-cache-maintenance");
            let phase = startup_profile::span("state-cache-maintenance");
            let mut trace = span.as_ref().map(|_| crate::store::CatalogMaintenanceTrace::default());
            let result = if let Some(trace) = trace.as_mut() {
                store.try_prune_catalog_cache_observed(&account, &[], trace)
            } else {
                store.try_prune_catalog_cache(&account, &[])
            };
            let pending = match result {
                Ok(Some(_)) => false,
                Ok(None) => true,
                Err(error) => {
                    eprintln!("bilicomics: startup catalog cache maintenance deferred: {error:#}");
                    true
                }
            };
            startup_profile::finish(phase, if pending { "partial" } else { "ok" });
            finish_startup_span("state-cache-maintenance", span, if pending { "partial" } else { "success" });
            if let Some(trace) = trace { performance::startup("catalog_cache_maintenance", &trace); }
            pending
        } else {
            defer_kindle_startup_work
        };
        let mut catalog = startup_step("state-catalog", || CatalogState::prepare(&store, &account, demo.as_deref()))?;
        if cache_maintenance_pending { catalog.defer_cache_maintenance(); }
        let account_ui = startup_step("state-account", || PreparedAccount::load(&store, &account, demo.as_deref()))?;
        if !defer_kindle_startup_work {
            // Warm the small deferred-intent preference before UI state is built.
            startup_step("state-intents", || {
                let _: Option<serde_json::Value> = store.preference(&account, "queued_download_intents")?;
                Ok(())
            })?;
        }
        let resume_comic = startup_step("state-resume-anchor", || {
            Ok(store.latest_anchor(&account)?.map(|(comic, _)| comic))
        })?;
        let selected = match options.initial_screen.as_str() {
            "reader" | "spread" | "detail" | "purchase" => catalog.comics.first().map(|comic| comic.id.clone()),
            "" if preferences.launch == "resume" => resume_comic.clone(),
            _ => None,
        };
        if let Some(selected) = selected {
            catalog.detail = startup_step("state-resume-detail", || store.load_detail(&account, &selected))?;
        }
        let route = startup_screen(&options.initial_screen, &preferences, resume_comic.is_some());
        if route == "search" {
            startup_step("state-input-dictionary", || {
                let _ = crate::input::PinyinInput::default().candidates();
                Ok(())
            })?;
        }
        let phase = startup_profile::span("state-cover-selection");
        let pending_cover_comics = catalog.startup_cover_comics(route, options.profile.is_scribe(), resume_comic.as_deref(), demo.is_some());
        startup_profile::finish(phase, "ok");
        Ok(PreparedAppMetadata {
            prepared: PreparedApp { options, data_dir, store, client, account,
                preferences, demo, catalog, account_ui, covers: VecDeque::new(), cover_failed: BTreeSet::new(), resume_comic },
            pending_cover_comics,
        })
    }

    /// Attach already prepared data without repeating filesystem or seed work.
    /// Keep the startup screen visible while advance_startup yields between steps.
    pub fn attach_prepared(
        ui: &AppWindow,
        prepared: PreparedApp,
        platform: Arc<Platform>,
        handle: tokio::runtime::Handle,
    ) -> Result<Rc<RefCell<Self>>> {
        let PreparedApp { options, data_dir, store, client, account,
            preferences, demo, catalog, account_ui, covers, cover_failed, resume_comic } = prepared;
        let cover_files = demo.as_ref().map(|demo| demo.covers.clone()).unwrap_or_default();
        let jobs = JobMailbox::new();
        let app = Rc::new(RefCell::new(Self {
            ui: ui.as_weak(), options: options.clone(), data_dir,
            platform, handle, store, client, account,
            epoch: 1, sequence: 0, pending: BTreeMap::new(), jobs,
            demo, preferences, catalog, account_ui: AccountState::default(),
            download_ui: DownloadState::default(), reading: None, downloads: None,
            lifecycle: LifecycleState::default(),
            startup_stage: Some(AttachStage::Covers), startup_resume_comic: resume_comic,
            startup_account: Some(account_ui), startup_covers: covers,
            route: "shelf".into(), detail_origin: "shelf".into(), reader_origin: "shelf".into(),
            purchase_origin: "detail".into(), auth_return: "account".into(),
            pending_network: None, network_verified_epoch: None,
            qr_key: None, qr_next_poll: Instant::now(), qr_polling: false,
            cover_files, cover_images: BTreeMap::new(), cover_sequence: 0,
            cover_pending: BTreeSet::new(), cover_failed,
            cover_state: covers::CoverState::default(),
            sleep_screen: sleep_screen::SleepScreenState::default(),
            toast_until: None, dirty: true, view_dirty: ViewDirty::default(),
            quitting: false, online: options.demo && !options.offline,
            last_clock: if options.demo { "16:23".into() } else {
                (chrono::Utc::now() + chrono::Duration::hours(8)).format("%H:%M").to_string()
            },
            last_device_query: Instant::now() - Duration::from_secs(60),
        }));
        Self::install_sleep_maintenance(&app)?;
        macro_rules! bind {
            ($model:ty, $section:literal) => {{
                let weak = Rc::downgrade(&app);
                ui.global::<$model>().on_action(move |action, value| {
                    if let Some(app) = weak.upgrade() {
                        let mut app = app.borrow_mut();
                        if let Err(error) = app.dispatch($section, action.as_str(), value.as_str()) {
                            eprintln!("bilicomics: application intent failed: {error:#}");
                            app.toast("common_storage_error");
                        }
                    }
                });
            }};
        }
        bind!(ShellModel, "shell");
        bind!(CatalogModel, "catalog");
        bind!(ReaderModel, "reader");
        bind!(AuthModel, "auth");
        bind!(AccountModel, "account");
        bind!(PurchaseModel, "purchase");
        bind!(DownloadModel, "downloads");
        let weak = Rc::downgrade(&app);
        ui.global::<Theme>().on_refresh(move |kind| {
            if let Some(app) = weak.upgrade() {
                if let Ok(app) = app.try_borrow() { app.refresh_feedback(kind.as_str()); }
            }
        });
        let weak_kindle = Rc::downgrade(&app);
        ui.global::<crate::ui::KindleTheme>().on_refresh(move |kind| {
            if let Some(app) = weak_kindle.upgrade() {
                if let Ok(app) = app.try_borrow() { app.refresh_feedback(kind.as_str()); }
            }
        });
        Ok(app)
    }

    /// Compatibility wrapper; production startup uses prepare on its worker.
    pub fn attach(ui: &AppWindow, options: AppOptions, platform: Arc<Platform>, handle: tokio::runtime::Handle) -> Result<Rc<RefCell<Self>>> {
        let prepared = Self::prepare(options)?;
        let app = Self::attach_prepared(ui, prepared, platform, handle)?;
        while !app.borrow_mut().advance_startup()? {}
        ui.global::<ShellModel>().set_booting(false);
        Ok(app)
    }

    pub fn is_starting(&self) -> bool { self.startup_stage.is_some() }

    pub fn starts_on_shelf(&self) -> bool { self.start_screen() == "shelf" }

    pub fn plain_shelf_is_visible(ui: &AppWindow) -> bool {
        let catalog = ui.global::<CatalogModel>();
        Self::shelf_surface_is_visible(ui) && catalog.get_shelf_state() == "ready"
            && !catalog.get_shelf_menu_open()
    }

    fn shelf_surface_is_visible(ui: &AppWindow) -> bool {
        let shell = ui.global::<ShellModel>();
        shell.get_route() == "shelf" && !shell.get_booting() && !shell.get_startup_error()
            && !shell.get_suspended() && shell.get_toast().is_empty()
            && !ui.global::<AuthModel>().get_net_visible() && !ui.global::<crate::ui::SleepScreenModel>().get_active()
    }

    #[cfg(all(feature = "kindle", target_os = "linux"))]
    pub fn shelf_render_scene(ui: &AppWindow) -> crate::performance::native_trace::ShelfRenderScene {
        use crate::performance::native_trace::{ShelfRenderScene, ShelfState};
        let shell = ui.global::<ShellModel>();
        if shell.get_startup_error() || shell.get_suspended() { return ShelfRenderScene::Other; }
        if shell.get_booting() { return ShelfRenderScene::Booting; }
        if shell.get_route() != "shelf" { return ShelfRenderScene::Other; }
        let catalog = ui.global::<CatalogModel>();
        if !Self::shelf_surface_is_visible(ui) || catalog.get_shelf_menu_open() {
            return ShelfRenderScene::Blocked;
        }
        match catalog.get_shelf_state().as_str() {
            "ready" if Self::shelf_has_projected_content(ui) => ShelfRenderScene::Shelf(ShelfState::Ready),
            "empty" => ShelfRenderScene::Shelf(ShelfState::Empty),
            "signed-out" => ShelfRenderScene::Shelf(ShelfState::SignedOut),
            _ => ShelfRenderScene::Blocked,
        }
    }

    #[cfg(all(feature = "kindle", target_os = "linux"))]
    fn shelf_has_projected_content(ui: &AppWindow) -> bool {
        use slint::Model;
        let catalog = ui.global::<CatalogModel>();
        if catalog.get_shelf_count_label().is_empty() { return false; }
        let filter = catalog.get_shelf_filter();
        let items = catalog.get_shelf_items();
        let shown = items.row_count();
        let titled_entry = (0..shown).any(|index| items.row_data(index).is_some_and(|item| !item.title.trim().is_empty()));
        let titled_resume = catalog.get_has_resume() && (ui.global::<Theme>().get_scribe() || filter == "all")
            && !catalog.get_resume().title.trim().is_empty();
        let filtered_empty = shown == 0 && match filter.as_str() {
            "finished" | "updated" => true,
            "downloaded" => catalog.get_local_download_count() >= 0,
            _ => false,
        };
        titled_entry || titled_resume || filtered_empty
    }

    /// Coalesce cheap stages while keeping UI mutation on this thread.
    pub fn advance_startup(&mut self) -> Result<bool> {
        self.advance_startup_with_budget(Duration::from_millis(4))
    }

    /// Complete all remaining UI-thread startup stages in a single turn once
    /// background fonts and prepared state are ready, avoiding intermediate
    /// event-loop yields and redundant loading redraws before the first Shelf.
    pub fn advance_startup_to_completion(&mut self) -> Result<bool> {
        loop {
            if self.is_suspended() { return Ok(false); }
            let previous = self.startup_stage;
            let previous_covers = self.startup_covers.len();
            if self.advance_startup_stage()? { return Ok(true); }
            if self.startup_stage == previous && self.startup_covers.len() == previous_covers {
                return Ok(false);
            }
        }
    }

    fn advance_startup_with_budget(&mut self, budget: Duration) -> Result<bool> {
        let started = Instant::now();
        loop {
            let previous = self.startup_stage;
            // A plain Shelf navigation and its view projection present one scene. Yielding
            // between them would send the navigation refresh while the splash is still visible.
            let commit_shelf = previous == Some(AttachStage::Route) && self.starts_on_shelf();
            if self.advance_startup_stage()? { return Ok(true); }
            if self.startup_stage == previous { return Ok(false); }
            if commit_shelf && self.route == "shelf" && self.startup_stage == Some(AttachStage::Views) { continue; }
            if started.elapsed() >= budget {
                return Ok(false);
            }
        }
    }

    fn advance_startup_stage(&mut self) -> Result<bool> {
        if self.is_suspended() { return Ok(false); }
        let Some(stage) = self.startup_stage else { return Ok(true); };
        let stage_name = match stage {
            AttachStage::Covers => "attach-covers",
            AttachStage::Catalog => "attach-catalog",
            AttachStage::Account => "attach-account",
            AttachStage::Downloads => "attach-downloads",
            AttachStage::Route => "attach-route",
            AttachStage::Views => "attach-views",
        };
        let span = startup_span(stage_name);
        let phase = startup_profile::span(stage_name);
        let result = (|| {
            match stage {
                AttachStage::Covers => {
                    let mut copied = 0;
                    while copied < COVER_ATTACH_BUDGET {
                        let Some(cover) = self.startup_covers.pop_front() else { break; };
                        copied += cover.pixels.as_bytes().len();
                        self.remember_cover_rgb(cover.comic_id, cover.path, cover.pixels);
                    }
                    if self.startup_covers.is_empty() { self.startup_stage = Some(AttachStage::Catalog); }
                }
                AttachStage::Catalog => {
                    if self.demo.is_some() {
                        self.initialize_demo_anchor()?;
                        self.load_store();
                    }
                    self.startup_stage = Some(AttachStage::Account);
                }
                AttachStage::Account => {
                    let prepared = self.startup_account.take().context("Account startup data was already consumed")?;
                    self.initialize_account_prepared(prepared)?;
                    self.startup_stage = Some(AttachStage::Downloads);
                }
                AttachStage::Downloads => {
                    if self.platform.is_kindle && self.demo.is_none() && self.start_screen() != "downloads" {
                        // Defer download metadata queries, client binding, and manager
                        // creation until after the first Shelf paint finishes.
                    } else {
                        self.initialize_downloads()?;
                        if self.platform.is_kindle {
                            self.prepare_download_manager_after(Duration::from_millis(250));
                        } else {
                            self.prepare_download_manager();
                        }
                    }
                    self.startup_stage = Some(AttachStage::Route);
                }
                AttachStage::Route => {
                    self.initialize_start_route()?;
                    self.startup_stage = Some(AttachStage::Views);
                }
                AttachStage::Views => {
                    let defer_kindle_io = self.platform.is_kindle && self.demo.is_none();
                    if defer_kindle_io {
                        self.cover_state.defer_startup_maintenance(Duration::from_millis(500));
                    } else {
                        self.schedule_cover_maintenance(true);
                    }
                    self.refresh_views()?;
                    self.startup_stage = None;
                    if defer_kindle_io {
                        self.background_after(
                            "startup:local-inventory",
                            Duration::from_millis(500),
                            || Ok(()),
                            |app, _| {
                                app.refresh_catalog_local_snapshot();
                            },
                        );
                        self.background_after(
                            "startup:downloads-init",
                            Duration::from_millis(550),
                            || Ok(()),
                            |app, _| {
                                if let Err(error) = app.ensure_downloads_initialized() {
                                    eprintln!("bilicomics: deferred download initialization failed: {error:#}");
                                }
                            },
                        );
                        self.background_after(
                            "startup:account-storage",
                            Duration::from_millis(600),
                            || Ok(()),
                            |app, _| {
                                app.schedule_storage_summary();
                            },
                        );
                        self.background_after(
                            "startup:secondary-fonts",
                            Duration::from_millis(700),
                            crate::fonts::Fonts::prepare_secondary_faces,
                            |app, result| {
                                match result.and_then(crate::fonts::Fonts::register_prepared_faces) {
                                    Ok(Some(serif_family)) => {
                                        if let Some(ui) = app.ui.upgrade() {
                                            ui.global::<crate::ui::Theme>().set_serif_font(serif_family.clone().into());
                                            ui.global::<crate::ui::KindleTheme>().set_serif_font(serif_family.into());
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(error) => {
                                        eprintln!("bilicomics: deferred secondary font registration failed: {error:#}");
                                    }
                                }
                            },
                        );
                    }
                    if defer_kindle_io && self.route == "shelf" && self.cover_images.is_empty() {
                        // Start cached cover decoding right after the first Shelf
                        // software render finishes so workers do not contend on CPU.
                        self.background_after("startup:load-covers", Duration::from_millis(150), || Ok(()), |app, _| {
                            app.dirty = true;
                        });
                    }
                    if self.route != "search" {
                        let dict_delay = if defer_kindle_io {
                            Duration::from_millis(650)
                        } else {
                            Duration::from_millis(250)
                        };
                        self.background_after("catalog:input-dictionary", dict_delay, || {
                            let _ = crate::input::PinyinInput::default().candidates();
                            Ok(())
                        }, |_, _| {});
                    }
                    return Ok(true);
                }
            }
            Ok(false)
        })();
        let outcome = match &result {
            Err(_) => "failed",
            Ok(_) if matches!(stage, AttachStage::Covers)
                && matches!(self.startup_stage, Some(AttachStage::Covers)) => "partial",
            Ok(_) => "success",
        };
        startup_profile::finish(phase, outcome);
        finish_startup_span(stage_name, span, outcome);
        result
    }

    pub(super) fn prepare_download_manager(&mut self) {
        self.prepare_download_manager_after(Duration::ZERO);
    }

    fn prepare_download_manager_after(&mut self, delay: Duration) {
        if self.demo.is_some() { return; }
        let trace = Operation::new("startup-manager");
        let data_dir = self.data_dir.clone();
        let account = self.account.clone();
        let epoch = self.epoch;
        let handle = self.handle.clone();
        if let Some(trace) = trace {
            trace.record("manager-request", &serde_json::json!({ "epoch": epoch }));
        }
        let source = match self.download_source() {
            Ok(source) => source,
            Err(error) => {
                if let Some(trace) = trace { trace.mark("manager-source-unavailable"); }
                self.source_failure(&error);
                return;
            }
        };
        if let Some(trace) = trace { trace.mark("manager-source-ready"); }
        let admission = match self.begin_job("startup-download-manager", false) {
            Ok(job) => job,
            Err(error) => {
                eprintln!("bilicomics: download manager preparation failed: {error:#}");
                self.toast("common_storage_error");
                return;
            }
        };
        self.background_reserved_after_traced("startup-download-manager", admission, delay, trace, move || {
            let span = trace.map(|trace| { trace.mark("manager-construct-begin"); Span::start() });
            let result = DownloadManager::new(&data_dir, account, epoch, Arc::new(source), handle);
            if let (Some(trace), Some(span)) = (trace, span) {
                let sample = span.finish();
                trace.record("manager-construct-end", &serde_json::json!({
                    "epoch": epoch, "outcome": if result.is_ok() { "success" } else { "failed" },
                    "wall_us": sample.wall_us, "cpu_us": sample.cpu_us,
                }));
            }
            result
        }, move |app, result| {
            if let Some(trace) = trace {
                trace.record("manager-result-apply", &serde_json::json!({
                    "epoch": app.epoch, "outcome": if result.is_ok() { "success" } else { "failed" },
                }));
            }
            match result {
                Ok(manager) => {
                    app.downloads = Some(manager);
                    if let Some(trace) = trace { trace.mark("manager-installed"); }
                    app.recover_downloads_traced(trace);
                }
                Err(error) => {
                    eprintln!("bilicomics: download manager preparation failed: {error:#}");
                    app.toast("common_storage_error");
                }
            }
        });
    }

    fn start_screen(&self) -> &str {
        startup_screen(&self.options.initial_screen, &self.preferences, self.startup_resume_comic.is_some())
    }

    fn initialize_start_route(&mut self) -> Result<()> {
        let start = self.start_screen().to_owned();
        if self.options.initial_screen.is_empty() && start == "reader" {
            let comic = self.startup_resume_comic.take().context("Startup resume anchor is missing")?;
            self.open_reader_for_comic(&comic)?;
        } else if start == "reader" || start == "detail" || start == "purchase" {
            let id = self.demo.as_ref().and_then(|demo| demo.comics.first()).map(|comic| comic.id.clone())
                .or_else(|| self.catalog.comics.first().map(|comic| comic.id.clone()));
            if let Some(id) = id {
                self.open_detail(&id)?;
                if start == "reader" { self.open_reader_for_comic(&id)?; }
                if start == "purchase" { self.open_purchase("2860113")?; }
            } else { self.navigate("shelf"); }
        } else { self.navigate(&start); }
        if self.demo.is_none() && !self.options.offline && self.client.session().is_some() {
            self.check_session();
        }
        Ok(())
    }
}

fn prepare_covers(data_dir: &Path, comics: &[Comic], demo: Option<&DemoData>) -> (VecDeque<PreparedCover>, BTreeSet<String>) {
    let entries: Vec<(&Comic, PathBuf)> = comics
        .iter()
        .take(covers::COVER_METADATA_LIMIT)
        .map(|comic| {
            let path = demo
                .and_then(|demo| demo.covers.get(&comic.id))
                .cloned()
                .unwrap_or_else(|| covers::cached_cover_path(data_dir, &comic.cover_url));
            (comic, path)
        })
        .collect();
    if entries.is_empty() {
        return (VecDeque::new(), BTreeSet::new());
    }
    let decode_one = |comic: &Comic, path: &Path| {
        if demo.is_some() {
            decode_cover_rgb(path)
        } else {
            covers::read_cached_cover_rgb(data_dir, &comic.cover_url)
        }
    };
    let workers = if entries.len() >= 4 { 2 } else { 1 };
    let decoded_slots: Vec<Result<Option<slint::SharedPixelBuffer<slint::Rgb8Pixel>>>> = if workers == 1 {
        entries.iter().map(|(comic, path)| decode_one(comic, path)).collect()
    } else {
        use std::sync::{Mutex, atomic::{AtomicUsize, Ordering}};
        let next = AtomicUsize::new(0);
        let slots: Vec<Mutex<Option<Result<Option<slint::SharedPixelBuffer<slint::Rgb8Pixel>>>>>> =
            (0..entries.len()).map(|_| Mutex::new(None)).collect();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let entries = &entries;
                let next = &next;
                let slots = &slots;
                let decode_one = &decode_one;
                scope.spawn(move || loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some((comic, path)) = entries.get(index) else { break; };
                    let outcome = decode_one(comic, path);
                    if let Ok(mut slot) = slots[index].lock() {
                        *slot = Some(outcome);
                    }
                });
            }
        });
        slots
            .into_iter()
            .map(|slot| slot.into_inner().ok().flatten().unwrap_or(Ok(None)))
            .collect()
    };

    let mut prepared = VecDeque::new();
    let mut failed = BTreeSet::new();
    let mut retained_bytes = 0;
    for ((comic, path), decoded) in entries.into_iter().zip(decoded_slots) {
        match decoded {
            Ok(Some(pixels)) => {
                let bytes = pixels.as_bytes().len();
                if retained_bytes + bytes > STARTUP_COVER_MEMORY { break; }
                retained_bytes += bytes;
                prepared.push_back(PreparedCover { comic_id: comic.id.clone(), path, pixels });
            }
            Ok(None) => {}
            Err(_) => { failed.insert(comic.id.clone()); }
        }
    }
    (prepared, failed)
}

fn read_cover_file_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Open a cached startup cover"),
    };
    let mut encoded = Vec::new();
    file.take(MAX_STARTUP_COVER_BYTES + 1).read_to_end(&mut encoded)?;
    anyhow::ensure!(encoded.len() as u64 <= MAX_STARTUP_COVER_BYTES, "Cached startup cover exceeds its byte limit");
    Ok(Some(encoded))
}

pub(super) fn decode_cover_rgb(path: &Path) -> Result<Option<slint::SharedPixelBuffer<slint::Rgb8Pixel>>> {
    read_cover_file_bytes(path)?.map(decode_cover_bytes_rgb).transpose()
}

#[cfg(test)]
pub(super) fn decode_cover_bytes(encoded: Vec<u8>) -> Result<(Vec<u8>, u32, u32)> {
    Ok(prepare_cover_rgba(decode_cover_image(encoded)?))
}

pub(super) fn prepare_cover_rgba(decoded: image::DynamicImage) -> (Vec<u8>, u32, u32) {
    let decoded = if decoded.width() > 480 || decoded.height() > 640 {
        decoded.thumbnail(480, 640)
    } else {
        decoded
    };
    let rgba = decoded.into_rgba8();
    let (width, height) = rgba.dimensions();
    (rgba.into_raw(), width, height)
}

/// Composite translucent cover pixels onto `Theme.fill` (`#dddddd`) so Slint's
/// software renderer takes its opaque RGB8 copy path without per-pixel alpha blending.
pub(super) fn rgba_to_rgb_on_fill(rgba: &[u8], width: u32, height: u32) -> slint::SharedPixelBuffer<slint::Rgb8Pixel> {
    const FILL: u16 = 0xdd;
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(width, height);
    for (dst, src) in buffer.make_mut_slice().iter_mut().zip(rgba.chunks_exact(4)) {
        let a = src[3];
        if a == 255 {
            *dst = slint::Rgb8Pixel::new(src[0], src[1], src[2]);
        } else {
            let alpha = a as u16;
            let inv = 255 - alpha;
            let blend = |c: u8| ((c as u16 * alpha + FILL * inv + 127) / 255) as u8;
            *dst = slint::Rgb8Pixel::new(blend(src[0]), blend(src[1]), blend(src[2]));
        }
    }
    buffer
}

pub(super) fn decode_cover_bytes_rgb(encoded: Vec<u8>) -> Result<slint::SharedPixelBuffer<slint::Rgb8Pixel>> {
    let decoded = decode_cover_image(encoded)?;
    match decoded {
        image::DynamicImage::ImageRgb8(rgb) => {
            let (width, height) = rgb.dimensions();
            Ok(slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(rgb.as_raw(), width, height))
        }
        image::DynamicImage::ImageLuma8(luma) => {
            let (width, height) = luma.dimensions();
            let mut buffer = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(width, height);
            for (dst, &g) in buffer.make_mut_slice().iter_mut().zip(luma.as_raw().iter()) {
                *dst = slint::Rgb8Pixel::new(g, g, g);
            }
            Ok(buffer)
        }
        other => {
            let rgba = other.into_rgba8();
            let (width, height) = rgba.dimensions();
            Ok(rgba_to_rgb_on_fill(rgba.as_raw(), width, height))
        }
    }
}

fn decode_cover_image(encoded: Vec<u8>) -> Result<image::DynamicImage> {
    anyhow::ensure!(encoded.len() as u64 <= MAX_STARTUP_COVER_BYTES, "Cover data exceeds its byte limit");
    let mut reader = image::ImageReader::new(Cursor::new(encoded)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode()?;
    Ok(if decoded.width() > 480 || decoded.height() > 640 {
        decoded.thumbnail(480, 640)
    } else {
        decoded
    })
}

fn seed_demo_resume(store: &Store, account: &str, demo: &DemoData) -> Result<()> {
    let Some(comic) = demo.fixture["continue_reading"]["comic_id"].as_u64().map(|id| id.to_string()) else { return Ok(()); };
    if store.load_anchor(account, &comic)?.is_some() { return Ok(()); }
    let Some(episode) = demo.fixture["continue_reading"]["episode_id"].as_u64().map(|id| id.to_string()) else { return Ok(()); };
    let Some(index) = demo.indices.iter().find(|index| index.episode_id == episode && !index.images.is_empty()) else { return Ok(()); };
    let page = demo.fixture["continue_reading"]["page"].as_u64().unwrap_or(1).saturating_sub(1) as usize;
    let mut core = ReaderCore::new(index.clone(), ReaderSettings::default())?;
    core.set_page(page.min(index.images.len() - 1))?;
    store.save_anchor(account, &comic, &core.anchor(now()))
}

#[cfg(test)]
#[path = "startup_session_tests.rs"]
mod session_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;

    fn with_final_attachment(work: impl FnOnce(&mut App, &AppWindow) -> Result<()> + Send + 'static) -> Result<()> {
        struct TestPlatform;
        impl slint::platform::Platform for TestPlatform {
            fn create_window_adapter(&self) -> std::result::Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
                use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer))
            }
        }
        std::thread::spawn(move || {
            slint::platform::set_platform(Box::new(TestPlatform))?;
            let ui = AppWindow::new()?;
            let directory = tempfile::tempdir()?;
            let (options, _) = startup_cover_fixture(directory.path())?;
            let platform = Arc::new(Platform::new(options.profile, false)?);
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            let app = App::attach_prepared(&ui, App::prepare(options)?, platform, runtime.handle().clone())?;
            let mut app = app.borrow_mut();
            for _ in 0..16 {
                if app.startup_stage == Some(AttachStage::Downloads) { return work(&mut app, &ui); }
                assert!(!app.advance_startup_stage()?);
            }
            anyhow::bail!("Startup did not reach Downloads")
        }).join().map_err(|_| anyhow::anyhow!("The isolated startup UI fixture panicked"))?
    }

    #[test]
    fn resolved_startup_screen_distinguishes_plain_shelf_from_welcome_and_resume() {
        let mut prefs = Preferences { onboarded: false, launch: "resume".into(), ..Preferences::default() };
        assert_eq!(startup_screen("", &prefs, true), "welcome");
        assert_eq!(startup_screen("library", &prefs, true), "shelf");
        prefs.onboarded = true;
        assert_eq!(startup_screen("", &prefs, false), "shelf");
        assert_eq!(startup_screen("", &prefs, true), "reader");
        prefs.launch = "shelf".into();
        assert_eq!(startup_screen("", &prefs, true), "shelf");
        assert_eq!(startup_screen("shelf", &prefs, true), "shelf");
        assert_eq!(startup_screen("spread", &prefs, false), "reader");
        assert_eq!(startup_screen("settings", &prefs, true), "account");
    }

    #[test]
    fn initial_shelf_render_excludes_booting_redirects_empty_states_and_overlays() -> Result<()> {
        with_final_attachment(|app, ui| {
            assert!(app.starts_on_shelf());
            app.options.initial_screen = "reader".into();
            assert!(!app.starts_on_shelf());
            let shell = ui.global::<ShellModel>();
            let catalog = ui.global::<CatalogModel>();
            shell.set_route("shelf".into());
            catalog.set_shelf_state("ready".into());
            assert!(!App::plain_shelf_is_visible(ui));
            shell.set_booting(false);
            assert!(App::plain_shelf_is_visible(ui));
            for route in ["reader", "login", "welcome", "account"] {
                shell.set_route(route.into());
                assert!(!App::plain_shelf_is_visible(ui));
            }
            shell.set_route("shelf".into());
            for state in ["empty", "signed-out", "syncing"] {
                catalog.set_shelf_state(state.into());
                assert!(!App::plain_shelf_is_visible(ui));
            }
            catalog.set_shelf_state("ready".into());
            catalog.set_shelf_menu_open(true);
            assert!(!App::plain_shelf_is_visible(ui));
            catalog.set_shelf_menu_open(false);
            ui.global::<AuthModel>().set_net_visible(true);
            assert!(!App::plain_shelf_is_visible(ui));
            ui.global::<AuthModel>().set_net_visible(false);
            shell.set_toast("notification".into());
            assert!(!App::plain_shelf_is_visible(ui));
            shell.set_toast("".into());
            ui.global::<crate::ui::SleepScreenModel>().set_active(true);
            assert!(!App::plain_shelf_is_visible(ui));
            ui.global::<crate::ui::SleepScreenModel>().set_active(false);
            shell.set_suspended(true);
            assert!(!App::plain_shelf_is_visible(ui));
            shell.set_suspended(false);
            shell.set_startup_error(true);
            assert!(!App::plain_shelf_is_visible(ui));
            shell.set_startup_error(false);
            assert!(App::plain_shelf_is_visible(ui));
            Ok(())
        })
    }

    #[cfg(all(feature = "kindle", target_os = "linux"))]
    #[test]
    fn shelf_render_scene_accepts_projected_ready_empty_and_signed_out_but_no_overlay() -> Result<()> {
        use crate::performance::native_trace::{ShelfRenderScene, ShelfState};
        with_final_attachment(|app, ui| {
            let shell = ui.global::<ShellModel>();
            let catalog = ui.global::<CatalogModel>();
            assert!(!app.advance_startup_with_budget(Duration::ZERO)?);
            assert!(app.advance_startup_with_budget(Duration::ZERO)?);
            assert_eq!(App::shelf_render_scene(ui), ShelfRenderScene::Booting);
            shell.set_booting(false);
            assert_eq!(App::shelf_render_scene(ui), ShelfRenderScene::Shelf(ShelfState::SignedOut));
            let mut placeholder = crate::ui::ComicItem { id: "1".into(), title: "Startup cover 1".into(), ..Default::default() };
            placeholder.cover = slint::Image::default();
            catalog.set_shelf_state("ready".into());
            catalog.set_shelf_items(model(Vec::new()));
            catalog.set_has_resume(false);
            assert_eq!(App::shelf_render_scene(ui), ShelfRenderScene::Blocked);
            catalog.set_shelf_filter("downloaded".into());
            catalog.set_local_download_count(-1);
            assert_eq!(App::shelf_render_scene(ui), ShelfRenderScene::Blocked);
            catalog.set_local_download_count(0);
            assert_eq!(App::shelf_render_scene(ui), ShelfRenderScene::Shelf(ShelfState::Ready));
            catalog.set_shelf_filter("all".into());
            catalog.set_shelf_items(model(vec![placeholder]));
            for (value, state) in [("ready", ShelfState::Ready), ("empty", ShelfState::Empty),
                ("signed-out", ShelfState::SignedOut)]
            {
                catalog.set_shelf_state(value.into());
                assert_eq!(App::shelf_render_scene(ui), ShelfRenderScene::Shelf(state));
                catalog.set_shelf_menu_open(true);
                assert_eq!(App::shelf_render_scene(ui), ShelfRenderScene::Blocked);
                catalog.set_shelf_menu_open(false);
            }
            catalog.set_shelf_state("syncing".into());
            assert_eq!(App::shelf_render_scene(ui), ShelfRenderScene::Blocked);
            catalog.set_shelf_state("ready".into());
            ui.global::<AuthModel>().set_net_visible(true);
            assert_eq!(App::shelf_render_scene(ui), ShelfRenderScene::Blocked);
            ui.global::<AuthModel>().set_net_visible(false);
            shell.set_toast("fixture".into());
            assert_eq!(App::shelf_render_scene(ui), ShelfRenderScene::Blocked);
            shell.set_toast("".into());
            ui.global::<crate::ui::SleepScreenModel>().set_active(true);
            assert_eq!(App::shelf_render_scene(ui), ShelfRenderScene::Blocked);
            ui.global::<crate::ui::SleepScreenModel>().set_active(false);
            shell.set_route("reader".into());
            assert_eq!(App::shelf_render_scene(ui), ShelfRenderScene::Other);
            Ok(())
        })
    }

    #[test]
    fn exhausted_budget_yields_before_shelf_navigation_but_not_before_its_views() -> Result<()> {
        with_final_attachment(|app, ui| {
            let shell = ui.global::<ShellModel>();
            assert!(!app.advance_startup_with_budget(Duration::ZERO)?);
            assert!(matches!(app.startup_stage, Some(AttachStage::Route)));
            assert_ne!(shell.get_route().as_str(), "shelf");
            assert!(app.advance_startup_with_budget(Duration::ZERO)?);
            assert!(!app.is_starting());
            assert_eq!(shell.get_route().as_str(), "shelf");
            let catalog = ui.global::<CatalogModel>();
            assert_eq!(catalog.get_shelf_state().as_str(), "signed-out");
            assert_eq!(catalog.get_shelf_items().row_count(), 0);
            assert!(shell.get_booting(), "Only the driver reveals the committed scene");
            Ok(())
        })
    }

    #[test]
    fn non_shelf_navigation_keeps_the_budget_boundary_before_views() -> Result<()> {
        with_final_attachment(|app, ui| {
            app.options.initial_screen = "settings".into();
            assert!(!app.advance_startup_with_budget(Duration::ZERO)?);
            assert!(!app.advance_startup_with_budget(Duration::ZERO)?);
            assert!(matches!(app.startup_stage, Some(AttachStage::Views)));
            assert_eq!(ui.global::<ShellModel>().get_route().as_str(), "account");
            assert!(ui.global::<ShellModel>().get_booting());
            Ok(())
        })
    }

    #[test]
    fn shelf_redirect_to_login_keeps_its_own_view_boundary() -> Result<()> {
        with_final_attachment(|app, ui| {
            assert!(!app.advance_startup_with_budget(Duration::ZERO)?);
            app.client = BiliClient::offline(&app.data_dir)?;
            app.client.replace_session(Some(AuthSession::default()))?;
            app.options.offline = false;
            assert!(!app.advance_startup_with_budget(Duration::ZERO)?);
            assert_eq!(ui.global::<ShellModel>().get_route().as_str(), "login");
            assert!(matches!(app.startup_stage, Some(AttachStage::Views)));
            assert!(ui.global::<ShellModel>().get_booting());
            Ok(())
        })
    }

    #[test]
    fn suspension_before_shelf_navigation_does_not_consume_the_commit() -> Result<()> {
        with_final_attachment(|app, ui| {
            assert!(!app.advance_startup_with_budget(Duration::ZERO)?);
            app.begin_suspend_intent_gate();
            assert!(!app.advance_startup_with_budget(Duration::ZERO)?);
            assert!(matches!(app.startup_stage, Some(AttachStage::Route)));
            assert_ne!(ui.global::<ShellModel>().get_route().as_str(), "shelf");
            assert!(ui.global::<ShellModel>().get_booting());
            Ok(())
        })
    }

    #[test]
    fn failed_shelf_projection_does_not_publish_ready_or_retry_navigation() -> Result<()> {
        with_final_attachment(|app, ui| {
            assert!(!app.advance_startup_with_budget(Duration::ZERO)?);
            let db = rusqlite::Connection::open(app.data_dir.join("state.sqlite3"))?;
            db.execute("DROP TABLE reading_anchors", [])?;
            assert!(app.advance_startup_with_budget(Duration::ZERO).is_err());
            assert!(matches!(app.startup_stage, Some(AttachStage::Views)));
            assert!(ui.global::<ShellModel>().get_booting());
            Ok(())
        })
    }

    fn encoded_cover(width: u32, height: u32, pixel: [u8; 4]) -> Result<Vec<u8>> {
        let source = image::RgbaImage::from_pixel(width, height, image::Rgba(pixel));
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(source).write_to(&mut encoded, image::ImageFormat::Png)?;
        Ok(encoded.into_inner())
    }

    fn startup_cover_fixture(data_dir: &Path) -> Result<(AppOptions, Vec<Comic>)> {
        let comics: Vec<_> = (1..=6).map(|id| Comic {
            id: id.to_string(), title: format!("Startup cover {id}"), favorite: true,
            cover_url: format!("https://fixture.invalid/startup-cover/{id}.png"), ..Comic::default()
        }).collect();
        let mut store = Store::open(data_dir.join("state.sqlite3"))?;
        store.save_catalog("guest", "shelf", &comics)?;
        store.set_preference("guest", "preferences", &Preferences { onboarded: true, ..Preferences::default() })?;
        std::fs::create_dir_all(data_dir.join("covers"))?;
        std::fs::write(covers::cached_cover_path(data_dir, &comics[0].cover_url), encoded_cover(2, 3, [17, 83, 149, 255])?)?;
        std::fs::write(covers::cached_cover_path(data_dir, &comics[1].cover_url), b"Corrupt startup cover fixture")?;
        std::fs::write(covers::cached_cover_path(data_dir, &comics[2].cover_url), encoded_cover(4097, 1, [255; 4])?)?;
        std::fs::File::create(covers::cached_cover_path(data_dir, &comics[3].cover_url))?
            .set_len(MAX_STARTUP_COVER_BYTES + 1)?;
        std::fs::create_dir(covers::cached_cover_path(data_dir, &comics[5].cover_url))?;
        let options = AppOptions { data_dir: data_dir.to_owned(), profile: DeviceProfile::Paperwhite5,
            demo: false, offline: true, initial_screen: "library".into(), landscape: false };
        Ok((options, comics))
    }

    fn cover_snapshot(prepared: &PreparedApp) -> Vec<(String, PathBuf, Vec<u8>, (u32, u32))> {
        prepared.covers.iter().map(|cover| (cover.comic_id.clone(), cover.path.clone(),
            cover.pixels.as_bytes().to_vec(), (cover.pixels.width(), cover.pixels.height()))).collect()
    }

    #[test]
    fn preparation_can_cross_the_worker_boundary_and_preserves_demo_isolation() -> Result<()> {
        fn require_send<T: Send>() {}
        require_send::<PreparedApp>();
        require_send::<PreparedAppMetadata>();
        let directory = tempfile::tempdir()?;
        let prepared = App::prepare(AppOptions { data_dir: directory.path().to_owned(),
            profile: DeviceProfile::Paperwhite5, demo: true, offline: true,
            initial_screen: String::new(), landscape: false })?;
        assert_eq!(prepared.data_dir, directory.path().join("demo"));
        assert!(prepared.client.session().is_none());
        assert_eq!(prepared.resume_comic.as_deref(), Some("28601"));
        assert!(prepared.demo.is_some());
        assert!(!directory.path().join("account").exists());
        Ok(())
    }

    #[test]
    fn metadata_defers_cover_inspection_until_finishing_and_reads_current_bytes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let (options, comics) = startup_cover_fixture(directory.path())?;
        let metadata = App::prepare_metadata(options)?;
        assert_eq!(metadata.pending_cover_comics, comics);
        assert!(metadata.prepared.covers.is_empty());
        assert!(metadata.prepared.cover_failed.is_empty());

        std::fs::write(covers::cached_cover_path(directory.path(), &comics[0].cover_url), b"Changed after metadata preparation")?;
        let pixel = [68, 102, 136, 255];
        std::fs::write(covers::cached_cover_path(directory.path(), &comics[1].cover_url), encoded_cover(2, 3, pixel)?)?;
        let prepared = metadata.prepare_covers()?;
        let actual_covers = cover_snapshot(&prepared);
        assert_eq!(actual_covers, vec![(comics[1].id.clone(), covers::cached_cover_path(directory.path(), &comics[1].cover_url),
            pixel[..3].repeat(6), (2, 3))]);
        assert_eq!(prepared.cover_failed, BTreeSet::from(["1".into(), "3".into(), "4".into(), "6".into()]));
        Ok(())
    }

    #[test]
    fn serial_and_split_preparation_preserve_cover_identity_pixels_and_failures() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let (options, _) = startup_cover_fixture(directory.path())?;
        let serial = App::prepare(options.clone())?;
        let split = App::prepare_metadata(options)?.prepare_covers()?;
        assert_eq!(serial.account, split.account);
        assert_eq!(serial.data_dir, split.data_dir);
        assert_eq!(serial.catalog.comics, split.catalog.comics);
        assert_eq!(serial.resume_comic, split.resume_comic);
        assert_eq!(serial.client.session(), split.client.session());
        assert_eq!(serde_json::to_value(&serial.preferences)?, serde_json::to_value(&split.preferences)?);
        assert_eq!(cover_snapshot(&serial), cover_snapshot(&split));
        assert_eq!(serial.covers.len(), 1);
        assert_eq!(serial.cover_failed, BTreeSet::from(["2".into(), "3".into(), "4".into(), "6".into()]));
        assert_eq!(serial.cover_failed, split.cover_failed);
        Ok(())
    }

    #[test]
    fn cached_cover_decoding_rejects_oversized_header_geometry() -> Result<()> {
        let source = image::RgbaImage::from_pixel(4097, 1, image::Rgba([255, 255, 255, 255]));
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(source).write_to(&mut encoded, image::ImageFormat::Png)?;
        assert!(decode_cover_bytes(encoded.into_inner()).is_err());
        Ok(())
    }

    #[test]
    fn a_partial_cover_batch_yields_before_consuming_the_remaining_attachment() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let client = BiliClient::new(None, directory.path())?;
        let mut app = super::super::test_support::app(directory.path(), DeviceProfile::Paperwhite5,
            client, runtime.handle().clone())?;
        app.startup_stage = Some(AttachStage::Covers);
        for (id, width, height) in [("first", 1200, 1200), ("remaining", 1, 1)] {
            let rgb = vec![255u8; width as usize * height as usize * 3];
            app.startup_covers.push_back(PreparedCover {
                comic_id: id.into(), path: directory.path().join(format!("{id}.png")),
                pixels: slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(&rgb, width, height),
            });
        }
        assert!(!app.advance_startup()?);
        assert!(matches!(app.startup_stage, Some(AttachStage::Covers)));
        assert_eq!(app.startup_covers.len(), 1);
        assert_eq!(app.startup_covers[0].comic_id, "remaining");
        assert_eq!(app.cover_images.len(), 1);
        Ok(())
    }

    #[test]
    fn suspension_keeps_attachment_pending_without_consuming_prepared_resources() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let client = BiliClient::new(None, directory.path())?;
        let mut app = super::super::test_support::app(directory.path(), DeviceProfile::Paperwhite5,
            client, runtime.handle().clone())?;
        app.startup_stage = Some(AttachStage::Account);
        app.begin_suspend_intent_gate();
        assert!(!app.advance_startup()?);
        assert!(matches!(app.startup_stage, Some(AttachStage::Account)));
        assert!(app.is_suspended());
        Ok(())
    }

    #[test]
    fn advance_startup_to_completion_finishes_all_stages_in_one_call() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let client = BiliClient::new(None, directory.path())?;
        let mut app = super::super::test_support::app(directory.path(), DeviceProfile::Paperwhite5,
            client, runtime.handle().clone())?;
        app.startup_stage = Some(AttachStage::Covers);
        app.startup_account = Some(PreparedAccount::load(&app.store, &app.account, None)?);
        for (id, width, height) in [("first", 1200, 1200), ("remaining", 1, 1)] {
            let rgb = vec![255u8; width as usize * height as usize * 3];
            app.startup_covers.push_back(PreparedCover {
                comic_id: id.into(), path: directory.path().join(format!("{id}.png")),
                pixels: slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(&rgb, width, height),
            });
        }
        assert!(app.advance_startup_to_completion()?);
        assert!(!app.is_starting());
        assert!(app.startup_covers.is_empty());
        assert_eq!(app.cover_images.len(), 2);
        Ok(())
    }
}
