//! Non-blocking async BiliComics online backend actor (`BackendWorkerHandle`).
//!
//! Lazily spawns a lightweight 2-worker Tokio runtime on the first online
//! command so cold startup, headless tests, and offline/demo sessions never pay
//! Tokio thread-pool initialization cost. Results are pushed back to the UI
//! thread via `kindle_eink_ui::AppProxy<BiliAction>` (`WakePipe`).

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kindle_eink_ui::AppProxy;
use tokio::sync::mpsc;

use crate::domain::{Comic, ComicDetail, Episode};
use crate::downloads::{DownloadEventKind, DownloadManager, DownloadRequest};
use crate::eink_ui::app::BiliAction;
use crate::eink_ui::state::ExploreTab;
use crate::source::{BiliClient, QrLoginState, SessionFile};
use crate::store::DownloadRecord;

/// Commands dispatched from the synchronous UI thread to the background Tokio actor.
#[derive(Clone, Debug)]
pub enum BackendCommand {
    StartQrLogin,
    CancelQrLogin,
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
    ToastError(String),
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
                }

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
                                        // Background poll loop (bounded to ~3 minutes).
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
                                                        emit(&p, BackendEvent::QrError(err.code));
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
                                                    if err.kind != crate::source::ErrorKind::Cancelled
                                                    {
                                                        emit(&p, BackendEvent::QrError(err.code));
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
                        BackendCommand::SignOut => {
                            client.cancel_login();
                            if let Ok(mut guard) = download_mgr.lock() {
                                *guard = None;
                            }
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
                            tokio::spawn(async move {
                                match c.recommendations().await {
                                    Ok(comics) => {
                                        let cover_jobs: Vec<(String, String)> = comics
                                            .iter()
                                            .take(8)
                                            .filter(|m| !m.cover_url.is_empty())
                                            .map(|m| (m.id.clone(), m.cover_url.clone()))
                                            .collect();
                                        emit(&p, BackendEvent::ExploreLoaded { tab, comics });
                                        fetch_covers_bg(&c, &p, &ddir, cover_jobs).await;
                                    }
                                    Err(err) => emit(&p, BackendEvent::ToastError(err.code)),
                                }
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
                                            fetch_covers_bg(&c, &p, &ddir, vec![(id, cover_url)])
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
                                let index = match c.image_index(&episode_id).await {
                                    Ok(idx) => idx,
                                    Err(err) => {
                                        emit(&p, BackendEvent::ToastError(err.code));
                                        return;
                                    }
                                };
                                let total = index.images.len();
                                emit(
                                    &p,
                                    BackendEvent::EpisodeIndexReady {
                                        comic_id,
                                        episode_id: episode_id.clone(),
                                        total_pages: total,
                                    },
                                );
                                let ep_dir = ddir.join("online-pages").join(&episode_id);
                                let _ = fs::create_dir_all(&ep_dir);
                                // Fetch current, +1, +2, and -1 in priority order.
                                let mut order = Vec::with_capacity(4);
                                if start_page < total {
                                    order.push(start_page);
                                }
                                if start_page + 1 < total {
                                    order.push(start_page + 1);
                                }
                                if start_page + 2 < total {
                                    order.push(start_page + 2);
                                }
                                if start_page > 0 && start_page - 1 < total {
                                    order.push(start_page - 1);
                                }
                                for page_idx in order {
                                    let target = ep_dir.join(format!("p-{page_idx:04}.img"));
                                    if target.is_file() {
                                        emit(
                                            &p,
                                            BackendEvent::OnlinePageReady {
                                                episode_id: episode_id.clone(),
                                                page_index: page_idx,
                                                path: target,
                                                total_pages: total,
                                            },
                                        );
                                        continue;
                                    }
                                    let tmp = ep_dir.join(format!("p-{page_idx:04}.tmp"));
                                    let _ = fs::remove_file(&tmp);
                                    if c.download_page_to(&index, page_idx, &tmp).await.is_ok()
                                        && fs::rename(&tmp, &target).is_ok()
                                    {
                                        emit(
                                            &p,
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
                            });
                        }
                        BackendCommand::ToggleFavorite { comic_id, favorite } => {
                            let c = client.clone();
                            tokio::spawn(async move {
                                let _ = c.set_favorite(&comic_id, favorite).await;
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
                                // Fallback: download episode pages directly if signed in fails.
                                emit(&proxy, BackendEvent::ToastError("session_missing".into()));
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
                    if let Ok(mut guard) = download_mgr.lock()
                        && let Some(mgr) = guard.as_mut()
                    {
                        for ev in mgr.drain_events(32) {
                            if matches!(
                                ev.kind,
                                DownloadEventKind::PageReady { .. }
                                    | DownloadEventKind::Completed
                                    | DownloadEventKind::Paused
                                    | DownloadEventKind::Cancelled
                                    | DownloadEventKind::Failed { .. }
                            ) && let Ok(store) = crate::store::Store::open(mgr.database_path())
                                && let Some((acct, _)) = client.credential_context()
                                && let Ok(list) = store.downloads(&acct)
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

async fn sync_shelf_task(client: &BiliClient, proxy: &AppProxy<BiliAction>, data_dir: &PathBuf) {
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
    data_dir: &PathBuf,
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
