//! Non-blocking async BiliComics online backend actor (`BackendWorkerHandle`).
//!
//! Lazily spawns a lightweight 2-worker Tokio runtime on the first online
//! command so cold startup, headless tests, and offline/demo sessions never pay
//! Tokio thread-pool initialization cost. Results are pushed back to the UI
//! thread via `kindle_eink_ui::AppProxy<BiliAction>` (`WakePipe`).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use kindle_eink_ui::AppProxy;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::domain::{Comic, ComicDetail, Episode};
use crate::downloads::{DownloadEventKind, DownloadManager, DownloadRequest};
use crate::eink_ui::app::BiliAction;
use crate::eink_ui::state::ExploreTab;
use crate::i18n;
use crate::source::{
    BiliClient, PurchaseMethod, PurchaseRequest, PurchaseScope, QrLoginState, QuoteScope,
    SessionFile,
};
use crate::store::DownloadRecord;

/// Number of uncached pages batched into a single `ImageToken` POST request
/// (1 P-256 keygen + 1 WASM signature + 1 HTTP POST for 8–16 pages).
pub const IMAGE_TOKEN_BATCH_WINDOW: usize = 12;

/// Bounded on-disk LRU cap for transient online reading pages (`online-pages/`).
pub const ONLINE_PAGES_DISK_QUOTA_BYTES: u64 = 64 * 1024 * 1024;

/// Commands dispatched from the synchronous UI thread to the background Tokio actor.
#[derive(Clone, Debug)]
pub enum BackendCommand {
    StartQrLogin,
    CancelQrLogin,
    RefreshSession,
    SignOut,
    SyncShelf,
    LoadExplore {
        tab: ExploreTab,
    },
    SearchCatalog {
        query: String,
    },
    LoadDetail {
        comic_id: String,
    },
    FetchEpisodePages {
        comic_id: String,
        episode_id: String,
        start_page: usize,
    },
    ToggleFavorite {
        comic_id: String,
        favorite: bool,
    },
    RecordHistory {
        comic_id: String,
        episode_id: String,
    },
    LoadWallet,
    FetchUnlockQuote {
        comic_id: String,
        episode_id: String,
    },
    UnlockEpisode {
        comic_id: String,
        episode_id: String,
        pay_amount: Option<f64>,
    },
    EnqueueDownload {
        comic: Comic,
        episode: Episode,
    },
    ToggleDownloadPause {
        task_id: String,
        pause: bool,
    },
    CancelDownload {
        task_id: String,
    },
    DownloadCover {
        comic_id: String,
        url: String,
    },
}

/// Asynchronous results delivered back to `BiliEinkApp::update` via `AppProxy`.
#[derive(Clone, Debug, PartialEq)]
pub enum BackendEvent {
    QrChallengeReady {
        url: String,
        key: String,
    },
    QrScanned,
    QrExpired,
    QrError(String),
    SignedIn {
        account_key: String,
        account_name: String,
    },
    SessionRefreshed {
        account_name: String,
    },
    SignedOut,
    ShelfSynced {
        comics: Vec<Comic>,
    },
    ExploreLoaded {
        tab: ExploreTab,
        comics: Vec<Comic>,
    },
    SearchResults {
        query: String,
        comics: Vec<Comic>,
    },
    DetailLoaded {
        detail: ComicDetail,
    },
    EpisodeIndexReady {
        comic_id: String,
        episode_id: String,
        total_pages: usize,
        page_dims: Vec<(u32, u32)>,
    },
    OnlinePageReady {
        episode_id: String,
        page_index: usize,
        path: PathBuf,
        total_pages: usize,
    },
    CoverDownloaded {
        comic_id: String,
        path: PathBuf,
    },
    DownloadUpdated {
        record: DownloadRecord,
    },
    WalletLoaded {
        summary: String,
    },
    UnlockQuoteReady {
        comic_id: String,
        episode_id: String,
        pay_gold: Option<f64>,
        wallet_summary: Option<String>,
    },
    EpisodeUnlocked {
        comic_id: String,
        episode_id: String,
    },
    ToastError(String),
}

/// Plan priority-ordered `ImageToken` batch windows around `start_page`.
///
/// Prioritizes `start_page > +1 > +2 > -1` followed by remaining forward pages,
/// skips pages already present on disk (`already_cached[idx] == true`), and
/// groups uncached page indices into windows of `window_size` (clamped to
/// `1..=16`, default `12`) so each window requires only one `prepare_image_batch`
/// call.
pub fn plan_online_fetch_windows(
    start_page: usize,
    total_pages: usize,
    already_cached: &[bool],
    window_size: usize,
) -> Vec<Vec<usize>> {
    if total_pages == 0 || start_page >= total_pages {
        return Vec::new();
    }
    let chunk_size = window_size.clamp(1, 16);
    let mut ordered = Vec::with_capacity(total_pages);
    let mut seen = vec![false; total_pages];

    let mut push_if_needed = |idx: usize| {
        if idx < total_pages && !seen[idx] {
            seen[idx] = true;
            if !already_cached.get(idx).copied().unwrap_or(false) {
                ordered.push(idx);
            }
        }
    };

    // Strict immediate reading priority: current > +1 > +2 > -1.
    push_if_needed(start_page);
    if start_page + 1 < total_pages {
        push_if_needed(start_page + 1);
    }
    if start_page + 2 < total_pages {
        push_if_needed(start_page + 2);
    }
    if start_page > 0 {
        push_if_needed(start_page - 1);
    }
    // Continue forward through the rest of the episode so a single batch covers 8-16 pages.
    for idx in (start_page + 3)..total_pages {
        push_if_needed(idx);
    }

    ordered
        .chunks(chunk_size)
        .map(|chunk| chunk.to_vec())
        .collect()
}

/// Enforce a bounded LRU disk quota (in bytes) on `<data_dir>/online-pages/`.
///
/// Evicts oldest-modified unprotected files across episode subdirectories until
/// total disk usage is `<= quota_bytes`, removing empty subdirectories afterward.
/// Returns the number of evicted files.
pub fn enforce_online_pages_quota(
    online_pages_dir: &Path,
    quota_bytes: u64,
    protect_paths: &[&Path],
) -> usize {
    let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    collect_regular_files(online_pages_dir, &mut entries);

    let mut total_bytes: u64 = entries.iter().map(|(_, sz, _)| *sz).sum();
    if total_bytes <= quota_bytes {
        return 0;
    }

    // Oldest (LRU) files first; deterministic tie-break by path.
    entries.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));

    let mut evicted = 0usize;
    for (path, size, _) in entries {
        if total_bytes <= quota_bytes {
            break;
        }
        if protect_paths.iter().any(|p| *p == path.as_path()) {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(size);
            evicted += 1;
            if let Some(parent) = path.parent()
                && parent != online_pages_dir
            {
                let _ = fs::remove_dir(parent);
            }
        }
    }
    evicted
}

fn collect_regular_files(dir: &Path, out: &mut Vec<(PathBuf, u64, SystemTime)>) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_regular_files(&path, out);
        } else if meta.is_file() {
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            out.push((path, meta.len(), mtime));
        }
    }
}

fn touch_file_mtime(path: &Path) {
    if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

fn explore_tab_order(tab: ExploreTab) -> Option<i32> {
    match tab {
        ExploreTab::All => None,
        ExploreTab::Hot => Some(0),
        ExploreTab::New => Some(1),
        ExploreTab::Completed => Some(3),
    }
}

fn format_wallet_summary(wallet: &Value) -> String {
    let gold = wallet
        .get("remain_gold")
        .or_else(|| wallet.get("gold"))
        .and_then(Value::as_f64);
    let coupon = wallet
        .get("remain_coupon")
        .or_else(|| wallet.get("coupon"))
        .and_then(Value::as_i64);
    let silver = wallet
        .get("remain_silver")
        .or_else(|| wallet.get("silver"))
        .and_then(Value::as_i64);
    let mut parts = Vec::new();
    if let Some(g) = gold {
        parts.push(i18n::format("eink_wallet_gold", &[("amount", format!("{g:.0}"))]));
    }
    if let Some(c) = coupon {
        parts.push(i18n::format("eink_wallet_coupon", &[("amount", c.to_string())]));
    }
    if let Some(s) = silver {
        parts.push(i18n::format("eink_wallet_silver", &[("amount", s.to_string())]));
    }
    if parts.is_empty() {
        i18n::text("eink_wallet_connected")
    } else {
        parts.join(" · ")
    }
}

/// Lazily-initialized handle to the background Tokio actor.
pub struct BackendWorkerHandle {
    data_dir: PathBuf,
    offline: bool,
    proxy: Option<AppProxy<BiliAction>>,
    tx: Mutex<Option<mpsc::UnboundedSender<BackendCommand>>>,
}

impl BackendWorkerHandle {
    pub fn new(data_dir: PathBuf, offline: bool) -> Self {
        Self {
            data_dir,
            offline,
            proxy: None,
            tx: Mutex::new(None),
        }
    }

    pub fn attach_proxy(&mut self, proxy: AppProxy<BiliAction>) {
        self.proxy = Some(proxy);
    }

    pub fn is_online_capable(&self) -> bool {
        !self.offline && self.proxy.is_some()
    }

    pub fn send(&self, cmd: BackendCommand) -> bool {
        if self.offline {
            return false;
        }
        let Some(proxy) = self.proxy.clone() else {
            return false;
        };
        let Ok(mut slot) = self.tx.lock() else {
            return false;
        };
        if slot.is_none() {
            if let Some(tx) = spawn_actor(self.data_dir.clone(), proxy) {
                *slot = Some(tx);
            } else {
                return false;
            }
        }
        if let Some(tx) = slot.as_ref() {
            tx.send(cmd).is_ok()
        } else {
            false
        }
    }
}

fn emit(proxy: &AppProxy<BiliAction>, event: BackendEvent) {
    let _ = proxy.send(BiliAction::Backend(event));
}

fn spawn_actor(
    data_dir: PathBuf,
    proxy: AppProxy<BiliAction>,
) -> Option<mpsc::UnboundedSender<BackendCommand>> {
    let (tx, mut rx) = mpsc::unbounded_channel::<BackendCommand>();
    let builder = std::thread::Builder::new().name("bili-online-actor".into());
    builder
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            else {
                return;
            };
            let handle = rt.handle().clone();
            rt.block_on(async move {
                let session_file = SessionFile::new(&data_dir);
                let initial_session = session_file.load().ok().flatten();
                let client = match BiliClient::new(initial_session.clone(), &data_dir) {
                    Ok(c) => c.with_session_file(session_file),
                    Err(err) => {
                        emit(&proxy, BackendEvent::ToastError(err.code));
                        return;
                    }
                };
                if let Some(sess) = &initial_session
                    && let Some(key) = sess.account_key()
                {
                    emit(
                        &proxy,
                        BackendEvent::SignedIn {
                            account_key: key.to_owned(),
                            account_name: sess.account_name().to_owned(),
                        },
                    );
                    if !sess.renewal_is_uncertain() {
                        let c = client.clone();
                        let p = proxy.clone();
                        tokio::spawn(async move {
                            refresh_session_task(&c, &p, false).await;
                        });
                    }
                }

                let cached_default_style_id: Arc<Mutex<Option<String>>> =
                    Arc::new(Mutex::new(None));
                let download_mgr: Arc<Mutex<Option<DownloadManager>>> = Arc::new(Mutex::new(None));
                let ensure_dl_mgr = |client: &BiliClient,
                                     mgr_slot: &Arc<Mutex<Option<DownloadManager>>>|
                 -> bool {
                    let Ok(mut guard) = mgr_slot.lock() else {
                        return false;
                    };
                    if guard.is_some() {
                        return true;
                    }
                    let Some((account_key, epoch)) = client.credential_context() else {
                        return false;
                    };
                    if let Ok(mgr) = DownloadManager::new(
                        &data_dir,
                        account_key,
                        epoch,
                        Arc::new(client.clone()),
                        handle.clone(),
                    ) {
                        *guard = Some(mgr);
                        true
                    } else {
                        false
                    }
                };

                let mut dl_poll_tick = tokio::time::interval(Duration::from_millis(500));
                dl_poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut dl_store: Option<(PathBuf, crate::store::Store)> = None;

                loop {
                    let maybe_cmd = tokio::select! {
                        cmd = rx.recv() => match cmd {
                            Some(c) => Some(c),
                            None => break,
                        },
                        _ = dl_poll_tick.tick() => None,
                    };
                    if let Some(cmd) = maybe_cmd {
                        match cmd {
                            BackendCommand::StartQrLogin => {
                                let c = client.clone();
                                let p = proxy.clone();
                                let ddir = data_dir.clone();
                                tokio::spawn(async move {
                                    match c.begin_qr().await {
                                        Ok(challenge) => {
                                            let key = challenge.key.clone();
                                            emit(
                                                &p,
                                                BackendEvent::QrChallengeReady {
                                                    url: challenge.url,
                                                    key: key.clone(),
                                                },
                                            );
                                            for _ in 0..90 {
                                                tokio::time::sleep(Duration::from_secs(2)).await;
                                                match c.poll_qr(&key).await {
                                                    Ok(QrLoginState::Waiting) => {}
                                                    Ok(QrLoginState::Scanned) => {
                                                        emit(&p, BackendEvent::QrScanned);
                                                    }
                                                    Ok(QrLoginState::Expired) => {
                                                        emit(&p, BackendEvent::QrExpired);
                                                        break;
                                                    }
                                                    Ok(QrLoginState::Confirmed(session)) => {
                                                        let acct_key = session
                                                            .account_key()
                                                            .unwrap_or("local")
                                                            .to_owned();
                                                        let acct_name =
                                                            session.account_name().to_owned();
                                                        if let Err(err) =
                                                            c.replace_session(Some(session))
                                                        {
                                                            emit(
                                                                &p,
                                                                BackendEvent::QrError(err.code),
                                                            );
                                                            break;
                                                        }
                                                        emit(
                                                            &p,
                                                            BackendEvent::SignedIn {
                                                                account_key: acct_key,
                                                                account_name: acct_name,
                                                            },
                                                        );
                                                        sync_shelf_task(&c, &p, &ddir).await;
                                                        break;
                                                    }
                                                    Err(err) => {
                                                        if err.kind
                                                            != crate::source::ErrorKind::Cancelled
                                                        {
                                                            emit(
                                                                &p,
                                                                BackendEvent::QrError(err.code),
                                                            );
                                                        }
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                        Err(err) => emit(&p, BackendEvent::QrError(err.code)),
                                    }
                                });
                            }
                            BackendCommand::CancelQrLogin => {
                                client.cancel_login();
                            }
                            BackendCommand::RefreshSession => {
                                let c = client.clone();
                                let p = proxy.clone();
                                tokio::spawn(async move {
                                    refresh_session_task(&c, &p, true).await;
                                });
                            }
                            BackendCommand::SignOut => {
                                client.cancel_login();
                                if let Ok(mut guard) = download_mgr.lock() {
                                    *guard = None;
                                }
                                dl_store = None;
                                let _ = client.replace_session(None);
                                emit(&proxy, BackendEvent::SignedOut);
                            }
                            BackendCommand::SyncShelf => {
                                let c = client.clone();
                                let p = proxy.clone();
                                let ddir = data_dir.clone();
                                tokio::spawn(async move {
                                    sync_shelf_task(&c, &p, &ddir).await;
                                });
                            }
                            BackendCommand::LoadExplore { tab } => {
                                let c = client.clone();
                                let p = proxy.clone();
                                let ddir = data_dir.clone();
                                let style_cache = Arc::clone(&cached_default_style_id);
                                tokio::spawn(async move {
                                    load_explore_task(&c, &p, &ddir, &style_cache, tab).await;
                                });
                            }
                            BackendCommand::SearchCatalog { query } => {
                                let c = client.clone();
                                let p = proxy.clone();
                                tokio::spawn(async move {
                                    match c.search(&query, 1, 30).await {
                                        Ok(comics) => {
                                            emit(&p, BackendEvent::SearchResults { query, comics });
                                        }
                                        Err(err) => emit(&p, BackendEvent::ToastError(err.code)),
                                    }
                                });
                            }
                            BackendCommand::LoadDetail { comic_id } => {
                                let c = client.clone();
                                let p = proxy.clone();
                                let ddir = data_dir.clone();
                                tokio::spawn(async move {
                                    match c.comic_detail(&comic_id).await {
                                        Ok(detail) => {
                                            let cover_url = detail.comic.cover_url.clone();
                                            let id = detail.comic.id.clone();
                                            emit(&p, BackendEvent::DetailLoaded { detail });
                                            if !cover_url.is_empty() {
                                                fetch_covers_bg(
                                                    &c,
                                                    &p,
                                                    &ddir,
                                                    vec![(id, cover_url)],
                                                )
                                                .await;
                                            }
                                        }
                                        Err(err) => emit(&p, BackendEvent::ToastError(err.code)),
                                    }
                                });
                            }
                            BackendCommand::FetchEpisodePages {
                                comic_id,
                                episode_id,
                                start_page,
                            } => {
                                let c = client.clone();
                                let p = proxy.clone();
                                let ddir = data_dir.clone();
                                tokio::spawn(async move {
                                    fetch_episode_pages_batched(
                                        &c,
                                        &p,
                                        &ddir,
                                        comic_id,
                                        episode_id,
                                        start_page,
                                    )
                                    .await;
                                });
                            }
                            BackendCommand::ToggleFavorite { comic_id, favorite } => {
                                let c = client.clone();
                                tokio::spawn(async move {
                                    let _ = c.set_favorite(&comic_id, favorite).await;
                                });
                            }
                            BackendCommand::RecordHistory {
                                comic_id,
                                episode_id,
                            } => {
                                let c = client.clone();
                                tokio::spawn(async move {
                                    let _ = c.add_history(&comic_id, &episode_id).await;
                                });
                            }
                            BackendCommand::LoadWallet => {
                                let c = client.clone();
                                let p = proxy.clone();
                                tokio::spawn(async move {
                                    match c.wallet().await {
                                        Ok(wallet) => {
                                            emit(
                                                &p,
                                                BackendEvent::WalletLoaded {
                                                    summary: format_wallet_summary(&wallet),
                                                },
                                            );
                                        }
                                        Err(err) => emit(&p, BackendEvent::ToastError(err.code)),
                                    }
                                });
                            }
                            BackendCommand::FetchUnlockQuote {
                                comic_id,
                                episode_id,
                            } => {
                                let c = client.clone();
                                let p = proxy.clone();
                                tokio::spawn(async move {
                                    let quote = c.purchase_info(&episode_id, QuoteScope::Basic).await;
                                    let wallet_summary =
                                        c.wallet().await.ok().map(|w| format_wallet_summary(&w));
                                    match quote {
                                        Ok(q) => {
                                            let pay_gold = q
                                                .get("pay_gold")
                                                .or_else(|| q.get("ep_original_gold"))
                                                .and_then(Value::as_f64);
                                            emit(
                                                &p,
                                                BackendEvent::UnlockQuoteReady {
                                                    comic_id,
                                                    episode_id,
                                                    pay_gold,
                                                    wallet_summary,
                                                },
                                            );
                                        }
                                        Err(err) => emit(&p, BackendEvent::ToastError(err.code)),
                                    }
                                });
                            }
                            BackendCommand::UnlockEpisode {
                                comic_id,
                                episode_id,
                                pay_amount,
                            } => {
                                let c = client.clone();
                                let p = proxy.clone();
                                tokio::spawn(async move {
                                    let req = PurchaseRequest {
                                        scope: PurchaseScope::Single {
                                            episode_id: episode_id.clone(),
                                            comic_id: Some(comic_id.clone()),
                                        },
                                        method: PurchaseMethod::Currency,
                                        pay_amount,
                                        coupon_id: None,
                                        coupon_ids: Vec::new(),
                                        free_gold_card_id: None,
                                        free_gold_amount: None,
                                    };
                                    match c.buy_episode(&req).await {
                                        Ok(_) => {
                                            emit(
                                                &p,
                                                BackendEvent::EpisodeUnlocked {
                                                    comic_id,
                                                    episode_id,
                                                },
                                            );
                                        }
                                        Err(err) => emit(&p, BackendEvent::ToastError(err.code)),
                                    }
                                });
                            }
                            BackendCommand::EnqueueDownload { comic, episode } => {
                                if ensure_dl_mgr(&client, &download_mgr) {
                                    let req = DownloadRequest {
                                        comic_id: comic.id.clone(),
                                        episode_id: episode.id.clone(),
                                        title: episode.title.clone(),
                                        comic_title: comic.title.clone(),
                                        expected_revision: None,
                                        retain: true,
                                        reader_generation: None,
                                        page_indices: None,
                                    };
                                    let enqueued = download_mgr
                                        .lock()
                                        .ok()
                                        .and_then(|mut g| g.as_mut().map(|m| m.enqueue_fresh(req)));
                                    match enqueued {
                                        Some(Ok(record)) => {
                                            emit(&proxy, BackendEvent::DownloadUpdated { record });
                                        }
                                        Some(Err(err)) => {
                                            emit(&proxy, BackendEvent::ToastError(err.to_string()));
                                        }
                                        None => {}
                                    }
                                } else {
                                    emit(
                                        &proxy,
                                        BackendEvent::ToastError("session_missing".into()),
                                    );
                                }
                            }
                            BackendCommand::ToggleDownloadPause { task_id, pause } => {
                                if let Ok(mut guard) = download_mgr.lock()
                                    && let Some(mgr) = guard.as_mut()
                                {
                                    if pause {
                                        let _ = mgr.pause(&task_id);
                                    } else if let Ok(record) = mgr.resume(&task_id) {
                                        emit(&proxy, BackendEvent::DownloadUpdated { record });
                                    }
                                }
                            }
                            BackendCommand::CancelDownload { task_id } => {
                                if let Ok(mut guard) = download_mgr.lock()
                                    && let Some(mgr) = guard.as_mut()
                                {
                                    let _ = mgr.cancel(&task_id);
                                }
                            }
                            BackendCommand::DownloadCover { comic_id, url } => {
                                let c = client.clone();
                                let p = proxy.clone();
                                let ddir = data_dir.clone();
                                tokio::spawn(async move {
                                    fetch_covers_bg(&c, &p, &ddir, vec![(comic_id, url)]).await;
                                });
                            }
                        }
                    }

                    // Drain any DownloadManager progress events non-blockingly.
                    let drained = if let Ok(mut guard) = download_mgr.lock()
                        && let Some(mgr) = guard.as_mut()
                    {
                        let events = mgr.drain_events(32);
                        if events.is_empty() {
                            None
                        } else {
                            Some((mgr.database_path().to_path_buf(), events))
                        }
                    } else {
                        None
                    };
                    if let Some((db_path, events)) = drained
                        && let Some((acct, _)) = client.credential_context()
                    {
                        for ev in events {
                            if matches!(
                                ev.kind,
                                DownloadEventKind::PageReady { .. }
                                    | DownloadEventKind::Completed
                                    | DownloadEventKind::Paused
                                    | DownloadEventKind::Cancelled
                                    | DownloadEventKind::Failed { .. }
                            ) && let Some(list) =
                                load_downloads_cached(&mut dl_store, &db_path, &acct)
                                && let Some(rec) = list.into_iter().find(|r| r.id == ev.task_id)
                            {
                                emit(&proxy, BackendEvent::DownloadUpdated { record: rec });
                            }
                        }
                    }
                }
            });
        })
        .ok()?;
    Some(tx)
}

/// Reuse a persistent SQLite [`crate::store::Store`] handle across download
/// progress events, opening lazily on first use and reopening only if the
/// database path changes or a query fails.
fn load_downloads_cached(
    cache: &mut Option<(PathBuf, crate::store::Store)>,
    db_path: &Path,
    account: &str,
) -> Option<Vec<DownloadRecord>> {
    let matches_path = cache.as_ref().is_some_and(|(p, _)| p == db_path);
    if !matches_path {
        *cache = None;
    }
    if let Some((_, store)) = cache.as_ref() {
        match store.downloads(account) {
            Ok(list) => return Some(list),
            Err(_) => {
                *cache = None;
            }
        }
    }
    let store = crate::store::Store::open(db_path).ok()?;
    let list = store.downloads(account).ok()?;
    *cache = Some((db_path.to_path_buf(), store));
    Some(list)
}

async fn refresh_session_task(
    client: &BiliClient,
    proxy: &AppProxy<BiliAction>,
    report_errors: bool,
) {
    let Some((account, epoch)) = client.credential_context() else {
        return;
    };
    let needs_confirm = client
        .session()
        .is_some_and(|s| s.needs_refresh_confirmation());

    if needs_confirm {
        match client.confirm_and_activate_for_session(&account, epoch).await {
            Ok(sess) => emit(
                proxy,
                BackendEvent::SessionRefreshed {
                    account_name: sess.account_name().to_owned(),
                },
            ),
            Err(err) if report_errors => emit(proxy, BackendEvent::ToastError(err.code)),
            Err(_) => {}
        }
        return;
    }

    match client.refresh_and_activate_for_session(&account, epoch).await {
        Ok(candidate) => {
            let needs_final_confirm = candidate.needs_refresh_confirmation();
            let account_name = candidate.account_name().to_owned();
            if needs_final_confirm
                && let Some((acct2, epoch2)) = client.credential_context()
            {
                let _ = client.confirm_and_activate_for_session(&acct2, epoch2).await;
            }
            emit(proxy, BackendEvent::SessionRefreshed { account_name });
        }
        Err(err) => {
            if err.kind == crate::source::ErrorKind::Authentication {
                emit(proxy, BackendEvent::SignedOut);
            } else if report_errors {
                emit(proxy, BackendEvent::ToastError(err.code));
            }
        }
    }
}

async fn load_explore_task(
    client: &BiliClient,
    proxy: &AppProxy<BiliAction>,
    data_dir: &Path,
    style_cache: &Arc<Mutex<Option<String>>>,
    tab: ExploreTab,
) {
    let comics_res = if let Some(order) = explore_tab_order(tab) {
        let mut style_id = style_cache.lock().ok().and_then(|g| g.clone());
        if style_id.is_none()
            && let Ok(meta) = client.categories().await
            && let Some(first) = meta.styles.first()
        {
            style_id = Some(first.id.clone());
            if let Ok(mut g) = style_cache.lock() {
                *g = style_id.clone();
            }
        }
        if let Some(sid) = style_id {
            match client.category_page(&sid, order, 1).await {
                Ok(page) if !page.comics.is_empty() => Ok(page.comics),
                _ => client.recommendations().await,
            }
        } else {
            client.recommendations().await
        }
    } else {
        client.recommendations().await
    };

    match comics_res {
        Ok(comics) => {
            let cover_jobs: Vec<(String, String)> = comics
                .iter()
                .take(8)
                .filter(|m| !m.cover_url.is_empty())
                .map(|m| (m.id.clone(), m.cover_url.clone()))
                .collect();
            emit(proxy, BackendEvent::ExploreLoaded { tab, comics });
            fetch_covers_bg(client, proxy, data_dir, cover_jobs).await;
        }
        Err(err) => emit(proxy, BackendEvent::ToastError(err.code)),
    }
}

async fn fetch_episode_pages_batched(
    client: &BiliClient,
    proxy: &AppProxy<BiliAction>,
    data_dir: &Path,
    comic_id: String,
    episode_id: String,
    start_page: usize,
) {
    let index = match client.image_index(&episode_id).await {
        Ok(idx) => idx,
        Err(err) => {
            emit(proxy, BackendEvent::ToastError(err.code));
            return;
        }
    };
    let total = index.images.len();
    let page_dims: Vec<(u32, u32)> = index.images.iter().map(|img| (img.width, img.height)).collect();
    emit(
        proxy,
        BackendEvent::EpisodeIndexReady {
            comic_id,
            episode_id: episode_id.clone(),
            total_pages: total,
            page_dims,
        },
    );
    if total == 0 {
        return;
    }

    let online_root = data_dir.join("online-pages");
    let ep_dir = online_root.join(&episode_id);
    let _ = fs::create_dir_all(&ep_dir);

    let mut cached = vec![false; total];
    for (page_idx, flag) in cached.iter_mut().enumerate() {
        let target = ep_dir.join(format!("p-{page_idx:04}.img"));
        if target.is_file() {
            *flag = true;
            if page_idx == start_page
                || page_idx == start_page + 1
                || page_idx == start_page + 2
                || (start_page > 0 && page_idx == start_page - 1)
            {
                touch_file_mtime(&target);
                emit(
                    proxy,
                    BackendEvent::OnlinePageReady {
                        episode_id: episode_id.clone(),
                        page_index: page_idx,
                        path: target,
                        total_pages: total,
                    },
                );
            }
        }
    }

    let windows = plan_online_fetch_windows(start_page, total, &cached, IMAGE_TOKEN_BATCH_WINDOW);
    // Fetch the immediate priority batch window (up to 12 pages per ImageToken POST).
    let Some(window) = windows.into_iter().next() else {
        return;
    };
    let batch_paths: Vec<String> = window
        .iter()
        .filter_map(|&idx| index.paths.get(idx).cloned())
        .collect();
    if batch_paths.len() != window.len() || batch_paths.is_empty() {
        return;
    }

    let batch = match client.prepare_image_batch(&batch_paths).await {
        Ok(b) => b,
        Err(err) => {
            emit(proxy, BackendEvent::ToastError(err.code));
            return;
        }
    };

    for (token_idx, page_idx) in window.into_iter().enumerate() {
        let target = ep_dir.join(format!("p-{page_idx:04}.img"));
        if target.is_file() {
            touch_file_mtime(&target);
            emit(
                proxy,
                BackendEvent::OnlinePageReady {
                    episode_id: episode_id.clone(),
                    page_index: page_idx,
                    path: target,
                    total_pages: total,
                },
            );
            continue;
        }
        let Ok(verified) = client.download_image(&batch, token_idx).await else {
            continue;
        };
        if let Some(desc) = index.images.get(page_idx)
            && (verified.width != desc.width || verified.height != desc.height)
        {
            continue;
        }
        let tmp = ep_dir.join(format!("p-{page_idx:04}.tmp"));
        let _ = fs::remove_file(&tmp);
        if fs::write(&tmp, &verified.bytes).is_ok() && fs::rename(&tmp, &target).is_ok() {
            enforce_online_pages_quota(
                &online_root,
                ONLINE_PAGES_DISK_QUOTA_BYTES,
                &[target.as_path()],
            );
            emit(
                proxy,
                BackendEvent::OnlinePageReady {
                    episode_id: episode_id.clone(),
                    page_index: page_idx,
                    path: target,
                    total_pages: total,
                },
            );
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
}

async fn sync_shelf_task(client: &BiliClient, proxy: &AppProxy<BiliAction>, data_dir: &Path) {
    let mut merged = Vec::new();
    let mut seen = BTreeSet::new();
    if let Ok(favs) = client.list_favorites(1, 50).await {
        for comic in favs {
            if seen.insert(comic.id.clone()) {
                merged.push(comic);
            }
        }
    }
    if let Ok(hist) = client.list_history(1, 50).await {
        for comic in hist {
            if seen.insert(comic.id.clone()) {
                merged.push(comic);
            }
        }
    }
    if !merged.is_empty() {
        let cover_jobs: Vec<(String, String)> = merged
            .iter()
            .take(8)
            .filter(|m| !m.cover_url.is_empty())
            .map(|m| (m.id.clone(), m.cover_url.clone()))
            .collect();
        emit(proxy, BackendEvent::ShelfSynced { comics: merged });
        fetch_covers_bg(client, proxy, data_dir, cover_jobs).await;
    }
}

async fn fetch_covers_bg(
    client: &BiliClient,
    proxy: &AppProxy<BiliAction>,
    data_dir: &Path,
    jobs: Vec<(String, String)>,
) {
    let dir = data_dir.join("cover-src");
    let _ = fs::create_dir_all(&dir);
    for (comic_id, url) in jobs {
        let target = dir.join(format!("{comic_id}.img"));
        if target.is_file() {
            emit(
                proxy,
                BackendEvent::CoverDownloaded {
                    comic_id,
                    path: target,
                },
            );
            continue;
        }
        if let Ok(verified) = client.download_cover(&url).await {
            let tmp = dir.join(format!("{comic_id}.tmp"));
            if fs::write(&tmp, &verified.bytes).is_ok() && fs::rename(&tmp, &target).is_ok() {
                emit(
                    proxy,
                    BackendEvent::CoverDownloaded {
                        comic_id,
                        path: target,
                    },
                );
            } else {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_downloads_cached_reuses_persistent_store_handle() {
        let dir = tempfile::tempdir().unwrap();
        let db1 = dir.path().join("state1.sqlite3");
        let db2 = dir.path().join("state2.sqlite3");
        let mut cache: Option<(PathBuf, crate::store::Store)> = None;

        // First call opens lazily and caches the handle.
        let first = load_downloads_cached(&mut cache, &db1, "acct_1");
        assert!(first.is_some());
        assert!(cache.as_ref().is_some_and(|(p, _)| p == &db1));
        let ptr_before = cache.as_ref().map(|(_, s)| s as *const crate::store::Store);

        // Second call for the same db path reuses the exact same handle.
        let second = load_downloads_cached(&mut cache, &db1, "acct_1");
        assert!(second.is_some());
        let ptr_after = cache.as_ref().map(|(_, s)| s as *const crate::store::Store);
        assert_eq!(ptr_before, ptr_after);

        // Switching db path reopens for the new path.
        let third = load_downloads_cached(&mut cache, &db2, "acct_1");
        assert!(third.is_some());
        assert!(cache.as_ref().is_some_and(|(p, _)| p == &db2));
    }
}
