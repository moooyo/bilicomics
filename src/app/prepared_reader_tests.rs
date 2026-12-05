//! Single-slot prediction ownership, invalidation, and presentation regressions.

use super::*;
use crate::{platform::DeviceProfile, source::BiliClient};
use std::sync::atomic::AtomicUsize;

fn index() -> ImageIndex {
    ImageIndex { episode_id: "prepared-reader-episode".into(), revision: "prepared-reader-revision".into(),
        images: (0..3).map(|position| PageDescriptor { id: format!("prepared-reader-page-{position}"),
            index: position, width: 16, height: 24 }).collect(), ..Default::default() }
}

fn files(directory: &std::path::Path) -> Result<ReaderFiles> {
    let paths = (0..3).map(|position| {
        let path = directory.join(format!("prepared-reader-{position}.png"));
        image::GrayImage::from_fn(16, 24, |x, y| image::Luma([
            ((x * 11 + y * 7 + position * 59) % 256) as u8])).save(&path)?;
        Ok(path)
    }).collect::<Result<Vec<_>>>()?;
    Ok(ReaderFiles::Demo { paths, strip: None, strip_active: false })
}

fn viewport(app: &App, core: &ReaderCore) -> Viewport {
    reader_viewport(app.platform.logical_viewport_size(), app.options.landscape,
        core.settings(), app.platform.scale_factor())
}

async fn app(directory: &std::path::Path) -> Result<(App, ReaderFiles)> {
    let client = BiliClient::offline(directory)?;
    let mut app = super::super::test_support::app(directory, DeviceProfile::Paperwhite5,
        client, tokio::runtime::Handle::current())?;
    let files = files(directory)?;
    let ReaderFiles::Demo { paths, .. } = &files else { unreachable!() };
    app.demo = Some(Arc::new(DemoData { comics: Vec::new(), details: Vec::new(), indices: vec![index()],
        pages: BTreeMap::from([(index().episode_id.clone(), paths.clone())]), covers: BTreeMap::new(),
        account_name: "Prepared reader fixture".into(), fixture: serde_json::json!({}),
        panels: BTreeMap::new(), strip: None, strip_panels: Vec::new() }));
    app.options.offline = true;
    app.route = "reader".into();
    let mut core = ReaderCore::new(index(), ReaderSettings { landscape_spread: false, ..Default::default() })?;
    let size = viewport(&app, &core);
    let PreparedOutcome::Ready(frame) = prepare_reader_frame(&mut core, &files, size, (8, 12), &AtomicBool::new(false))?
        else { anyhow::bail!("The fixture must have a real presented frame"); };
    let mut state = ReadingState::pending("prepared-reader-comic".into(), index().episode_id,
        41, SavedReaderPreferences::default(), false, true);
    state.original_index = Some(index());
    state.core = Some(core.clone());
    state.presented_core = Some(core);
    state.page = raster_image(frame.page);
    state.metadata = frame.metadata;
    state.loading = false;
    app.reading = Some(state);
    Ok((app, files))
}

fn readable(app: &mut App) {
    app.reading.as_mut().unwrap().detail = Some(ComicDetail {
        episodes: vec![Episode { id: index().episode_id, access: EpisodeAccess::Free,
            ..Default::default() }], ..Default::default() });
}

fn target(app: &App) -> (ReaderCore, NextFrameKey) {
    let state = app.reading.as_ref().unwrap();
    let presented = state.presented_core.as_ref().unwrap();
    let mut core = presented.clone();
    assert_eq!(core.step(true), ReaderMove::Moved);
    let key = NextFrameKey { epoch: app.epoch, generation: state.generation,
        origin_version: state.version, origin: FrameInput::new(presented), target: FrameInput::new(&core),
        viewport: viewport(app, &core), landscape: app.options.landscape };
    (core, key)
}

fn candidate(app: &App, files: &ReaderFiles) -> Result<NextFrame> {
    let (core, key) = target(app);
    prepare_next_frame(core, key, files, &AtomicBool::new(false), None)?
        .context("The fixture must prepare the next frame")
}

fn publish_candidate(app: &mut App, frame: NextFrame) {
    let key = frame.key.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    app.reading.as_mut().unwrap().next_frame = NextFrameSlot::Preparing {
        key: key.clone(), cancelled: cancelled.clone() };
    app.apply_next_frame(key, cancelled, None, Ok(Some(frame)));
}

struct QueuedPrediction {
    cancelled: Arc<AtomicBool>,
    callbacks: Arc<AtomicUsize>,
    sequence: u64,
}

fn queue_candidate(app: &mut App, frame: NextFrame) -> Result<QueuedPrediction> {
    let key = frame.key.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let callback_flag = cancelled.clone();
    let callbacks = Arc::new(AtomicUsize::new(0));
    let applied = callbacks.clone();
    let epoch = app.epoch;
    let sequence = app.sequence.checked_add(1).context("The queued fixture sequence is exhausted")?;
    let (ticket, delivery) = app.jobs.try_begin_with_delivery(epoch, sequence, "reader-prepare-next")?
        .context("The isolated fixture must admit its actual speculative result")?;
    app.sequence = sequence;
    assert!(app.pending.insert("reader-prepare-next".into(), sequence).is_none());
    app.reading.as_mut().unwrap().next_frame = NextFrameSlot::Preparing {
        key: key.clone(), cancelled: cancelled.clone() };
    // Publishing owns the real delivery permit inside the queued callback.
    // Setup must not apply the prepared result or promote its slot directly.
    assert!(ticket.publish(super::super::jobs::JobEvent { epoch, sequence, key: "reader-prepare-next".into(),
        apply: Box::new(move |app| {
            assert!(!app.jobs.speculative_delivery_available(), "The callback must retain its result permit");
            applied.fetch_add(1, Ordering::SeqCst);
            app.apply_next_frame(key, callback_flag, None, Ok(Some(frame)));
        }) }, delivery));
    assert_eq!(callbacks.load(Ordering::SeqCst), 0);
    assert!(!app.jobs.speculative_delivery_available());
    Ok(QueuedPrediction { cancelled, callbacks, sequence })
}

async fn finish_render(app: &mut App) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            app.tick()?;
            let state = app.reading.as_ref().context("The fixture reader disappeared")?;
            anyhow::ensure!(state.error.is_none(), "The foreground fixture render failed");
            if !state.loading && !state.rendering { return Ok::<(), anyhow::Error>(()); }
            tokio::task::yield_now().await;
        }
    }).await.context("The foreground fixture render did not finish")?
}

struct DeferredPrediction {
    cancelled: Arc<AtomicBool>,
    release: tokio::sync::oneshot::Sender<()>,
    exits: Arc<AtomicUsize>,
    callbacks: Arc<AtomicUsize>,
}

async fn defer_prediction(app: &mut App, files: &ReaderFiles) -> Result<DeferredPrediction> {
    let (core, key) = target(app);
    // Other parallel tests may briefly own the process budget. Retry admission
    // only in the fixture, then use an explicit worker boundary for assertions.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let cancelled = Arc::new(AtomicBool::new(false));
            let (started, did_start) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            let exits = Arc::new(AtomicUsize::new(0));
            let worker_exits = exits.clone();
            let callbacks = Arc::new(AtomicUsize::new(0));
            let applied = callbacks.clone();
            let worker_flag = cancelled.clone();
            let callback_flag = cancelled.clone();
            let worker_key = key.clone();
            let callback_key = key.clone();
            let worker_core = core.clone();
            let worker_files = files.clone();
            let admitted = app.background_speculative("reader-prepare-next", None, cancelled.clone(), move || {
                let frame = prepare_next_frame(worker_core, worker_key, &worker_files, &worker_flag, None)?;
                anyhow::ensure!(frame.is_some(), "The fixture prediction must contain real pixels");
                started.send(()).map_err(|_| anyhow::anyhow!("The prediction admission receiver closed"))?;
                released.blocking_recv().context("The prediction fixture was not released")?;
                worker_exits.fetch_add(1, Ordering::SeqCst);
                Ok(frame)
            }, move |app, result| {
                applied.fetch_add(1, Ordering::SeqCst);
                app.apply_next_frame(callback_key, callback_flag, None, result);
            });
            if !admitted {
                tokio::task::yield_now().await;
                continue;
            }
            app.reading.as_mut().unwrap().next_frame = NextFrameSlot::Preparing {
                key: key.clone(), cancelled: cancelled.clone() };
            if did_start.await.is_ok() {
                return Ok::<_, anyhow::Error>(DeferredPrediction { cancelled, release, exits, callbacks });
            }
            // Foreground work from another test can preempt an admitted job
            // before its body starts. Drain that real completion before retry.
            while app.pending.contains_key("reader-prepare-next") {
                app.tick()?;
                tokio::task::yield_now().await;
            }
        }
    }).await.context("The prediction fixture never reached its worker boundary")?
}

#[tokio::test]
async fn prepared_completion_keeps_the_live_frame_model_and_checkpoint_unchanged() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);
    app.save_reading_position()?;
    let frame = candidate(&app, &files)?;
    let state = app.reading.as_mut().unwrap();
    let page = state.page.clone();
    let anchor = state.displayed_anchor(0).unwrap().0;
    let metadata = state.metadata;
    let version = state.version;
    state.performance_presented = Some(Operation::fixture(90, "reader"));
    state.performance_model_id = Some(90);
    publish_candidate(&mut app, frame);
    let state = app.reading.as_ref().unwrap();
    assert!(matches!(state.next_frame, NextFrameSlot::Ready(_)));
    assert!(state.next_frame.retained_bytes() <= NEXT_FRAME_BYTES);
    assert_eq!(state.page, page);
    assert_eq!(state.metadata, metadata);
    assert_eq!(state.version, version);
    assert_eq!(state.core.as_ref().unwrap().anchor(0), anchor);
    assert_eq!(state.displayed_anchor(0).unwrap().0, anchor);
    assert_eq!(state.performance_presented.map(Operation::id), Some(90));
    assert_eq!(state.performance_model_id, Some(90));
    assert!(!state.history_sent);
    assert!(state.last_dark_fraction.is_none());
    assert_eq!(app.store.load_anchor(&app.account, "prepared-reader-comic")?.unwrap().page_index, 0);
    app.close_reader()?;
    let resources = app.reader_resource_snapshot();
    assert_eq!(resources["prepared_frame_state"], "empty");
    assert_eq!(resources["prepared_frame_bytes"], 0);
    Ok(())
}

#[tokio::test]
async fn a_real_next_navigation_consumes_the_slot_under_its_new_render_version() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);
    let frame = candidate(&app, &files)?;
    let expected_anchor = frame.core.anchor(0);
    let expected_metadata = frame.frame.metadata;
    let expected_pixels = frame.frame.page.pixels.clone();
    publish_candidate(&mut app, frame);
    // Keep this test focused on the consumed frame rather than a second prediction.
    app.reading.as_mut().unwrap().detail = None;
    app.save_reading_position()?;
    let previous = app.reading.as_ref().unwrap().page.clone();
    let old_version = app.reading.as_ref().unwrap().version;
    app.reader_action_traced("turn", "next", Some(Operation::fixture(91, "reader")))?;
    let state = app.reading.as_ref().unwrap();
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    assert_eq!(state.version, old_version.wrapping_add(1));
    assert_eq!(state.rendering_version, Some(state.version));
    assert_eq!(state.page, previous);
    assert_eq!(state.displayed_anchor(0).unwrap().0.page_index, 0);
    assert_eq!(app.store.load_anchor(&app.account, "prepared-reader-comic")?.unwrap().page_index, 0);
    finish_render(&mut app).await?;
    let state = app.reading.as_ref().unwrap();
    assert_eq!(state.presented_core.as_ref().unwrap().anchor(0), expected_anchor);
    assert_eq!(state.metadata, expected_metadata);
    assert_eq!(state.page.to_rgb8().unwrap().as_bytes().as_ptr(), expected_pixels.as_bytes().as_ptr());
    assert_eq!(state.performance_presented.map(Operation::id), Some(91));
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    app.save_reading_position()?;
    assert_eq!(app.store.load_anchor(&app.account, "prepared-reader-comic")?.unwrap().page_index, 1);
    Ok(())
}

#[tokio::test]
async fn next_input_collects_a_completed_mailbox_prediction_before_changing_its_origin() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);
    app.save_reading_position()?;
    let frame = candidate(&app, &files)?;
    let expected_anchor = frame.core.anchor(0);
    let expected_metadata = frame.frame.metadata;
    let expected_pixels = frame.frame.page.pixels.clone();
    let QueuedPrediction { cancelled, callbacks, sequence } = queue_candidate(&mut app, frame)?;
    let previous = app.reading.as_ref().unwrap().page.clone();
    let previous_anchor = app.reading.as_ref().unwrap().displayed_anchor(0).unwrap().0;
    let version = app.reading.as_ref().unwrap().version;
    assert_eq!(app.pending.get("reader-prepare-next"), Some(&sequence));

    // No tick runs between publication and the actual input handler. The
    // normal foreground worker must still recheck the source before import.
    app.reader_action("turn", "next")?;
    assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    assert!(!cancelled.load(Ordering::Acquire));
    assert!(!app.pending.contains_key("reader-prepare-next"));
    assert!(app.jobs.speculative_delivery_available());
    let state = app.reading.as_ref().unwrap();
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    assert_eq!(state.version, version.wrapping_add(1));
    assert_eq!(state.rendering_version, Some(state.version));
    assert_eq!(state.page, previous);
    assert_eq!(state.displayed_anchor(0).unwrap().0, previous_anchor);
    assert_eq!(app.store.load_anchor(&app.account, "prepared-reader-comic")?.unwrap().page_index, 0);

    finish_render(&mut app).await?;
    let state = app.reading.as_ref().unwrap();
    assert_eq!(state.presented_core.as_ref().unwrap().anchor(0), expected_anchor);
    assert_eq!(state.metadata, expected_metadata);
    assert_eq!(state.page.to_rgb8().unwrap().as_bytes().as_ptr(), expected_pixels.as_bytes().as_ptr());
    assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    app.close_reader()?;
    Ok(())
}

#[tokio::test]
async fn a_queued_prediction_still_rechecks_changed_png_bytes_before_reusing_pixels() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);
    let frame = candidate(&app, &files)?;
    let expected_anchor = frame.core.anchor(0);
    // Keep this allocation alive so a new render cannot reuse its address.
    let old_pixels = frame.frame.page.pixels.clone();
    let queued = queue_candidate(&mut app, frame)?;
    let ReaderFiles::Demo { paths, .. } = &files else { unreachable!() };
    image::GrayImage::from_pixel(16, 24, image::Luma([238])).save(&paths[1])?;
    let previous = app.reading.as_ref().unwrap().page.clone();
    let previous_anchor = app.reading.as_ref().unwrap().displayed_anchor(0).unwrap().0;

    app.reader_action("turn", "next")?;
    assert_eq!(queued.callbacks.load(Ordering::SeqCst), 1);
    assert_eq!(app.reading.as_ref().unwrap().page, previous);
    assert_eq!(app.reading.as_ref().unwrap().displayed_anchor(0).unwrap().0, previous_anchor);
    finish_render(&mut app).await?;
    let state = app.reading.as_ref().unwrap();
    let actual = state.page.to_rgb8().unwrap();
    assert_eq!(state.presented_core.as_ref().unwrap().anchor(0), expected_anchor);
    assert_ne!(actual.as_bytes().as_ptr(), old_pixels.as_bytes().as_ptr());
    assert_ne!(actual.as_bytes(), old_pixels.as_bytes());
    app.close_reader()?;
    Ok(())
}

#[tokio::test]
async fn cancelled_or_stale_viewport_mailbox_predictions_are_not_collected_by_next_input() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    for guard in ["cancelled", "stale-viewport"] {
        let directory = tempfile::tempdir()?;
        let (mut app, files) = app(directory.path()).await?;
        readable(&mut app);
        let mut frame = candidate(&app, &files)?;
        let expected_anchor = frame.core.anchor(0);
        let old_pixels = frame.frame.page.pixels.clone();
        if guard == "stale-viewport" { frame.key.viewport.width += 1; }
        let queued = queue_candidate(&mut app, frame)?;
        if guard == "cancelled" { queued.cancelled.store(true, Ordering::Release); }
        let previous = app.reading.as_ref().unwrap().page.clone();
        let previous_anchor = app.reading.as_ref().unwrap().displayed_anchor(0).unwrap().0;

        app.reader_action("turn", "next")?;
        assert_eq!(queued.callbacks.load(Ordering::SeqCst), 0, "Input collected a {guard} prediction");
        assert!(queued.cancelled.load(Ordering::Acquire));
        assert_eq!(app.reading.as_ref().unwrap().page, previous);
        assert_eq!(app.reading.as_ref().unwrap().displayed_anchor(0).unwrap().0, previous_anchor);
        finish_render(&mut app).await?;
        let state = app.reading.as_ref().unwrap();
        assert_eq!(state.presented_core.as_ref().unwrap().anchor(0), expected_anchor);
        assert_ne!(state.page.to_rgb8().unwrap().as_bytes().as_ptr(), old_pixels.as_bytes().as_ptr(),
            "The fallback reused a {guard} queued allocation");
        app.close_reader()?;
    }
    Ok(())
}

#[tokio::test]
async fn next_frame_keys_reject_rapid_reverse_epoch_generation_viewport_and_settings_changes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (mut app, _) = app(directory.path()).await?;
    let (_, key) = target(&app);
    let state = app.reading.as_mut().unwrap();
    assert!(key.origin_is_current(state, app.epoch, key.viewport, false));
    state.core.as_mut().unwrap().step(true);
    state.version = state.version.wrapping_add(1);
    assert!(key.target_is_current(state, app.epoch, key.viewport, false));
    assert!(!key.target_is_current(state, app.epoch.wrapping_add(1), key.viewport, false));
    assert!(!key.target_is_current(state, app.epoch, Viewport::new(key.viewport.width + 1, key.viewport.height), false));
    assert!(!key.target_is_current(state, app.epoch, key.viewport, true));
    state.generation = state.generation.wrapping_add(1);
    assert!(!key.target_is_current(state, app.epoch, key.viewport, false));
    state.generation = key.generation;
    let settings = state.core.as_ref().unwrap().settings().clone();
    let mut changed = settings.clone();
    changed.footer = !changed.footer;
    state.core.as_mut().unwrap().update_settings(changed)?;
    assert!(!key.target_is_current(state, app.epoch, key.viewport, false));
    state.core.as_mut().unwrap().update_settings(settings)?;
    state.core.as_mut().unwrap().step(false);
    state.version = state.version.wrapping_add(1);
    assert!(!key.target_is_current(state, app.epoch, key.viewport, false));
    state.core.as_mut().unwrap().step(true);
    state.version = state.version.wrapping_add(1);
    assert!(!key.target_is_current(state, app.epoch, key.viewport, false));
    state.version = key.origin_version.wrapping_add(1);
    let mut revision = index();
    revision.revision = "replaced-reader-revision".into();
    let mut replacement = ReaderCore::new(revision, state.core.as_ref().unwrap().settings().clone())?;
    replacement.set_page(1)?;
    state.core = Some(replacement);
    assert!(!key.target_is_current(state, app.epoch, key.viewport, false));
    Ok(())
}

#[tokio::test]
async fn prediction_admission_skips_unsupported_or_unsettled_reader_positions() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (mut app, _) = app(directory.path()).await?;
    readable(&mut app);
    let original = app.reading.as_ref().unwrap().presented_core.clone().unwrap();
    for case in ["panel", "strip", "spread", "last-source", "transition", "queued", "unsettled"] {
        let state = app.reading.as_mut().unwrap();
        state.core = Some(original.clone());
        state.presented_core = Some(original.clone());
        state.queued.clear();
        let core = state.core.as_mut().unwrap();
        let mut settings = core.settings().clone();
        match case {
            "panel" => settings.mode = DisplayMode::Panel,
            "strip" => settings.mode = DisplayMode::Strip,
            "spread" => { settings.landscape_spread = true; core.set_landscape(true); }
            "last-source" => core.set_page(2)?,
            "transition" => { core.set_page(2)?; core.step(true); }
            "queued" => state.queued.push_back(("turn".into(), "next".into(), None)),
            "unsettled" => core.set_page(1)?,
            _ => unreachable!(),
        }
        core.update_settings(settings)?;
        if case != "unsettled" { state.presented_core = state.core.clone(); }
        let sequence = app.sequence;
        app.request_next_frame();
        assert!(matches!(app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Empty), "Unexpected prediction for {case}");
        assert_eq!(app.sequence, sequence, "Unexpected background admission for {case}");
    }
    for fit in [FitMode::Original, FitMode::Height, FitMode::Width] {
        let dir = tempfile::tempdir()?;
        let (mut fit_app, _) = self::app(dir.path()).await?;
        readable(&mut fit_app);
        let state = fit_app.reading.as_mut().unwrap();
        let core = state.core.as_mut().unwrap();
        let mut settings = core.settings().clone();
        settings.fit = fit;
        core.update_settings(settings)?;
        state.presented_core = state.core.clone();
        let sequence = fit_app.sequence;
        fit_app.request_next_frame();
        assert!(matches!(fit_app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Preparing { .. }),
            "Discrete fit {fit:?} should admit next-page preloading");
        assert_eq!(fit_app.sequence, sequence + 1, "Expected background admission for {fit:?}");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                fit_app.tick()?;
                if matches!(fit_app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Ready(_)) {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::task::yield_now().await;
            }
        }).await.context("Discrete-fit speculative prediction did not finish")??;
        fit_app.close_reader()?;
    }
    Ok(())
}

#[tokio::test]
async fn footer_changes_and_settled_sleep_revoke_only_the_speculative_frame() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);
    let frame = candidate(&app, &files)?;
    publish_candidate(&mut app, frame);
    let version = app.reading.as_ref().unwrap().version;
    app.reader_action("setting", "show-footer:off")?;
    assert!(matches!(app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Empty));
    assert_eq!(app.reading.as_ref().unwrap().version, version);
    app.reader_action("setting", "show-footer:on")?;
    let frame = candidate(&app, &files)?;
    publish_candidate(&mut app, frame);
    let token = app.reading.as_ref().unwrap().render_cancelled.clone();
    let anchor = app.reading.as_ref().unwrap().displayed_anchor(0).unwrap().0;
    let page = app.reading.as_ref().unwrap().page.clone();
    app.reading.as_mut().unwrap().next_frame_retry_pending = true;
    app.reading.as_mut().unwrap().next_frame_waiting_for_idle = true;
    app.suspend()?;
    let state = app.reading.as_ref().unwrap();
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    assert!(!state.next_frame_retry_pending && !state.next_frame_waiting_for_idle);
    assert_eq!(state.version, version);
    assert!(!token.load(Ordering::Acquire));
    assert_eq!(state.page, page);
    // A resumed eligible reader may independently try a fresh prediction.
    app.reading.as_mut().unwrap().detail = None;
    app.resume()?;
    assert_eq!(app.reading.as_ref().unwrap().displayed_anchor(0).unwrap().0, anchor);
    assert!(matches!(app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Empty));
    Ok(())
}

#[tokio::test]
async fn sleep_discards_a_completed_prediction_waiting_in_the_mailbox() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    let frame = candidate(&app, &files)?;
    let key = frame.key.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let callback_flag = cancelled.clone();
    app.reading.as_mut().unwrap().next_frame = NextFrameSlot::Preparing {
        key: key.clone(), cancelled: cancelled.clone() };
    let (epoch, sequence, ticket) = app.begin_job("reader-prepare-next", false)?;
    let delivery = ticket.acquire_delivery().await.context("The fixture mailbox must admit its result")?;
    let callbacks = Arc::new(AtomicUsize::new(0));
    let applied = callbacks.clone();
    assert!(ticket.publish(super::super::jobs::JobEvent { epoch, sequence, key: "reader-prepare-next".into(),
        apply: Box::new(move |app| {
            applied.fetch_add(1, Ordering::SeqCst);
            app.apply_next_frame(key, callback_flag, None, Ok(Some(frame)));
        }) }, delivery));
    let version = app.reading.as_ref().unwrap().version;
    let render_token = app.reading.as_ref().unwrap().render_cancelled.clone();
    app.suspend()?;
    assert!(cancelled.load(Ordering::Acquire));
    assert!(!render_token.load(Ordering::Acquire));
    assert_eq!(app.reading.as_ref().unwrap().version, version);
    assert!(matches!(app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Empty));
    assert!(!app.pending.contains_key("reader-prepare-next"));
    assert!(app.jobs.take().is_none());
    app.resume()?;
    app.tick()?;
    assert_eq!(callbacks.load(Ordering::SeqCst), 0);
    assert_eq!(app.reading.as_ref().unwrap().displayed_anchor(0).unwrap().0.page_index, 0);
    Ok(())
}

#[tokio::test]
async fn sleep_cancels_speculation_without_revoking_an_initial_reader_render() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (mut app, _) = app(directory.path()).await?;
    let (_, key) = target(&app);
    let cancelled = Arc::new(AtomicBool::new(false));
    let state = app.reading.as_mut().unwrap();
    state.next_frame = NextFrameSlot::Preparing { key, cancelled: cancelled.clone() };
    state.presented_core = None;
    state.page = slint::Image::default();
    state.loading = true;
    state.rendering = true;
    state.rendering_version = Some(state.version);
    let version = state.version;
    let initial = state.render_cancelled.clone();
    app.begin_suspend_intent_gate();
    let state = app.reading.as_ref().unwrap();
    assert!(cancelled.load(Ordering::Acquire));
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    assert!(!initial.load(Ordering::Acquire));
    assert!(state.loading && state.rendering);
    assert_eq!(state.version, version);
    assert_eq!(state.rendering_version, Some(version));
    Ok(())
}

#[tokio::test]
async fn obsolete_epoch_or_expired_access_cannot_install_or_consume_prepared_pixels() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);
    let frame = candidate(&app, &files)?;
    let key = frame.key.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    app.reading.as_mut().unwrap().next_frame = NextFrameSlot::Preparing {
        key: key.clone(), cancelled: cancelled.clone() };
    app.epoch = app.epoch.wrapping_add(1);
    app.apply_next_frame(key, cancelled, None, Ok(Some(frame)));
    assert!(matches!(app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Empty));
    let frame = candidate(&app, &files)?;
    publish_candidate(&mut app, frame);
    let page = app.reading.as_ref().unwrap().page.clone();
    app.reading.as_mut().unwrap().detail.as_mut().unwrap().episodes[0].expires_at = Some(now() - 1);
    app.reader_action("turn", "next")?;
    let state = app.reading.as_ref().unwrap();
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    assert!(state.error.is_some());
    assert_eq!(state.page, page);
    assert_eq!(state.displayed_anchor(0).unwrap().0.page_index, 0);
    assert!(!state.rendering);
    Ok(())
}

#[tokio::test]
async fn shared_payload_accounting_counts_aliases_once_and_rejects_distinct_oversized_frames() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);
    let mut frame = candidate(&app, &files)?;
    let large = rgba_raster(vec![255; 1860 * 2480 * 4], 1860, 2480);
    frame.frame.page = large.clone();
    frame.frame.second = Some(large);
    assert!(frame.retained_bytes() < NEXT_FRAME_BYTES, "Two handles must count their one allocation once");
    frame.frame.second = Some(rgba_raster(vec![255; 1860 * 2480 * 4], 1860, 2480));
    frame.frame.overview = Some(rgba_raster(vec![255; 1860 * 2480 * 4], 1860, 2480));
    assert!(frame.retained_bytes() > NEXT_FRAME_BYTES);
    publish_candidate(&mut app, frame);
    assert!(matches!(app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Empty));
    for _ in 0..8 {
        let frame = candidate(&app, &files)?;
        assert!(frame.retained_bytes() > frame.frame.page.pixels.byte_len() as u64);
        publish_candidate(&mut app, frame);
        assert!(matches!(app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Ready(_)));
        app.reading.as_mut().unwrap().next_frame.cancel();
        assert_eq!(app.reading.as_ref().unwrap().next_frame.retained_bytes(), 0);
    }
    app.close_reader()?;
    assert_eq!(app.reader_resource_snapshot()["prepared_frame_bytes"], 0);
    Ok(())
}

#[test]
fn prediction_metadata_accounting_includes_reserved_panel_capacity() -> Result<()> {
    let mut core = ReaderCore::new(index(), ReaderSettings::default())?;
    let before = core.retained_preparation_metadata_bytes();
    let mut panels = Vec::with_capacity(4096);
    panels.push(NormalizedRect { x: 0.0, y: 0.0, width: 1.0, height: 1.0 });
    let reserved = panels.capacity() * std::mem::size_of::<NormalizedRect>();
    core.set_panel_map("prepared-reader-page-0", panels)?;
    assert!(core.retained_preparation_metadata_bytes() >= before + reserved as u64);
    Ok(())
}

#[tokio::test]
async fn a_predicted_source_notification_retires_the_slot_without_invalidating_visible_work() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);
    let frame = candidate(&app, &files)?;
    publish_candidate(&mut app, frame);
    let state = app.reading.as_ref().unwrap();
    let page = state.page.clone();
    let version = state.version;
    let event = DownloadEvent { account_epoch: app.epoch, task_id: "prepared-source-notification".into(),
        generation: 1, kind: DownloadEventKind::PageReady { episode_id: index().episode_id,
            revision: index().revision, page_id: index().images[1].id.clone(), page_index: 1,
            path: PathBuf::from("unused-prepared-notification.png"), retained: false,
            completed_pages: 2, total_pages: 3 } };
    assert!(!app.reader_download_dependency_changed(&event));
    let state = app.reading.as_ref().unwrap();
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    assert_eq!(state.version, version);
    assert_eq!(state.page, page);
    assert!(!state.rendering);
    Ok(())
}

#[tokio::test]
async fn preload_off_releases_ready_pixels_and_reenable_offers_a_new_prediction() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);
    let frame = candidate(&app, &files)?;
    let expected = frame.core.anchor(0);
    let expected_metadata = frame.frame.metadata;
    publish_candidate(&mut app, frame);
    let state = app.reading.as_ref().unwrap();
    let generation = state.generation;
    let version = state.version;
    let anchor = state.displayed_anchor(0).unwrap().0;
    let page = state.page.clone();
    app.account_action("preload", "0")?;
    let state = app.reading.as_ref().unwrap();
    assert_eq!(app.preferences.preload, 0);
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    assert_eq!(state.next_frame.retained_bytes(), 0);
    assert_eq!((state.generation, state.version), (generation, version));
    assert_eq!(state.displayed_anchor(0).unwrap().0, anchor);
    assert_eq!(state.page, page);
    assert!(!app.pending.contains_key("reader-prepare-next"));
    let sequence = app.sequence;
    app.request_next_frame();
    assert_eq!(app.sequence, sequence);
    assert!(matches!(app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Empty));

    app.reader_action("turn", "next")?;
    assert_eq!(app.reading.as_ref().unwrap().displayed_anchor(0).unwrap().0, anchor);
    finish_render(&mut app).await?;
    let state = app.reading.as_ref().unwrap();
    assert_eq!(state.displayed_anchor(0).unwrap().0, expected);
    assert_eq!(state.metadata, expected_metadata);
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    let version = state.version;
    // One setting intent must survive busy admission through the idle marker.
    // Repeating the intent here would conceal a lost deferred opportunity.
    app.account_action("preload", "3")?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            app.tick()?;
            let state = app.reading.as_ref().unwrap();
            assert_eq!((state.generation, state.version), (generation, version));
            assert_eq!(state.displayed_anchor(0).unwrap().0, expected);
            if matches!(state.next_frame, NextFrameSlot::Ready(_)) { return Ok::<(), anyhow::Error>(()); }
            tokio::task::yield_now().await;
        }
    }).await.context("Re-enabling preloading did not offer a fresh prediction")??;
    assert_eq!(app.preferences.preload, 3);
    app.close_reader()?;
    assert_eq!(app.reader_resource_snapshot()["prepared_frame_bytes"], 0);
    Ok(())
}

#[tokio::test]
async fn direct_reader_frame_bypasses_rgb_until_overlay_and_resumes_when_closed() -> Result<()> {
    struct CaptureSink(std::sync::Mutex<Option<DirectReaderFrame>>);
    impl crate::platform::DirectReaderFrameSink for CaptureSink {
        fn set_direct_reader_frame(&self, frame: Option<DirectReaderFrame>) {
            *self.0.lock().unwrap() = frame;
        }
    }
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    app.options.demo = false;
    let sink = Arc::new(CaptureSink(std::sync::Mutex::new(None)));
    app.platform.set_direct_reader_frame_sink(sink.clone())?;
    readable(&mut app);

    let mut core = app.reading.as_ref().unwrap().core.clone().unwrap();
    let vp = viewport(&app, &core);
    let outcome = prepare_reader_frame_profiled_mode(&mut core, &files, vp, (1, 1),
        &AtomicBool::new(false), None, true)?;
    let PreparedOutcome::Ready(ref frame) = outcome else { anyhow::bail!("Expected ready deferred frame"); };
    assert!(frame.page.pixels.is_deferred_luma());
    let expected_luma = frame.page.pixels.luma_arc().unwrap();
    let expected_ptr = expected_luma.as_ptr();
    let (generation, version) = {
        let state = app.reading.as_mut().unwrap();
        state.rendering = true;
        state.rendering_version = Some(state.version);
        state.rendering_viewport = Some(vp);
        state.requested_viewport = Some(vp);
        (state.generation, state.version)
    };
    app.apply_prepared_reader(generation, version, None, Ok(PreparedReader { core, outcome, presented_proof: None }));

    // Unobstructed reading: direct Gray8 frame published, RGB8 Slint image NOT materialized yet.
    {
        let published = sink.0.lock().unwrap();
        let direct = published.as_ref().expect("Direct Gray8 frame must be published");
        assert_eq!((direct.width, direct.height), (vp.width, vp.height));
        assert_eq!(direct.luma.as_ptr(), expected_ptr);
    }
    assert_eq!(app.reading.as_ref().unwrap().page.size().width, 0);
    assert!(app.reading.as_ref().unwrap().has_presented_page());

    // Opening menu must clear the direct-Gray8 bypass and lazily materialize RGB8 for Slint.
    app.reading.as_mut().unwrap().menu = true;
    app.sync_presented_reader_dithering();
    assert!(sink.0.lock().unwrap().is_none());
    let rgb = app.reading.as_ref().unwrap().page.to_rgb8().expect("Overlay must materialize RGB8");
    assert_eq!((rgb.width(), rgb.height()), (vp.width, vp.height));
    assert_eq!(rgb.as_bytes()[0], expected_luma[0]);

    // Closing menu re-publishes the exact same direct Gray8 frame.
    app.reading.as_mut().unwrap().menu = false;
    app.sync_presented_reader_dithering();
    assert_eq!(sink.0.lock().unwrap().as_ref().unwrap().luma.as_ptr(), expected_ptr);
    Ok(())
}

#[tokio::test]
async fn apply_prepared_reader_defers_speculative_worker_until_next_idle_tick() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);

    let mut core = app.reading.as_ref().unwrap().core.clone().unwrap();
    let vp = viewport(&app, &core);
    let outcome = prepare_reader_frame_profiled_mode(&mut core, &files, vp, (1, 1),
        &AtomicBool::new(false), None, false)?;
    let (generation, version) = {
        let state = app.reading.as_mut().unwrap();
        state.rendering = true;
        state.rendering_version = Some(state.version);
        state.rendering_viewport = Some(vp);
        state.requested_viewport = Some(vp);
        (state.generation, state.version)
    };
    let sequence_before = app.sequence;
    app.apply_prepared_reader(generation, version, None, Ok(PreparedReader { core, outcome, presented_proof: None }));

    // Presentation must not spawn the N+1 speculative worker before the active
    // frame has been written and submitted.
    let state = app.reading.as_ref().unwrap();
    assert!(state.next_frame_deferred);
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    assert_eq!(app.sequence, sequence_before);
    assert!(!app.pending.contains_key("reader-prepare-next"));

    // The next idle tick admits the deferred N+1 worker.
    app.tick()?;
    let state = app.reading.as_ref().unwrap();
    assert!(!state.next_frame_deferred);
    assert!(matches!(state.next_frame, NextFrameSlot::Preparing { .. }));
    assert_eq!(app.sequence, sequence_before + 1);
    app.close_reader()?;
    Ok(())
}

#[tokio::test]
async fn direct_reader_frame_hits_apply_synchronously_when_source_stamp_is_unchanged() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    struct CaptureSink(std::sync::Mutex<Option<DirectReaderFrame>>);
    impl crate::platform::DirectReaderFrameSink for CaptureSink {
        fn set_direct_reader_frame(&self, frame: Option<DirectReaderFrame>) {
            *self.0.lock().unwrap() = frame;
        }
    }
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    let sink = Arc::new(CaptureSink(std::sync::Mutex::new(None)));
    app.platform.set_direct_reader_frame_sink(sink.clone())?;
    readable(&mut app);

    let (next_core, key) = target(&app);
    let next = prepare_next_frame_mode(next_core, key, &files, &AtomicBool::new(false), None, true)?
        .context("Prepared deferred next frame should succeed")?;
    let expected_ptr = next.frame.page.pixels.luma_arc().unwrap().as_ptr();
    app.reading.as_mut().unwrap().next_frame = NextFrameSlot::Ready(Box::new(next));

    let sequence_before = app.sequence;
    app.reader_action("turn", "next")?;
    // Synchronous fast path applied page 1 immediately with zero background worker.
    assert_eq!(app.sequence, sequence_before);
    assert!(!app.pending.contains_key("reader-render"));
    let state = app.reading.as_ref().unwrap();
    assert!(!state.loading && !state.rendering);
    assert_eq!(state.displayed_anchor(0).unwrap().0.page_index, 1);
    assert_eq!(sink.0.lock().unwrap().as_ref().unwrap().luma.as_ptr(), expected_ptr);
    assert!(state.next_frame_deferred);
    app.close_reader()?;
    Ok(())
}

#[tokio::test]
async fn disabled_preloading_rejects_late_predictions_and_foreground_candidates() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);
    let frame = candidate(&app, &files)?;
    app.preferences.preload = 0;
    publish_candidate(&mut app, frame);
    assert!(matches!(app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Empty));

    // Inject a late slot to exercise the consumer's independent preference
    // fence. Its poisoned metadata makes accidental reuse observable.
    let mut stale = candidate(&app, &files)?;
    let expected = stale.core.anchor(0);
    stale.frame.metadata.left_page = -71;
    app.reading.as_mut().unwrap().next_frame = NextFrameSlot::Ready(Box::new(stale));
    app.reader_action("turn", "next")?;
    assert!(matches!(app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Empty));
    finish_render(&mut app).await?;
    let state = app.reading.as_ref().unwrap();
    assert_eq!(state.displayed_anchor(0).unwrap().0, expected);
    assert_eq!(state.metadata.left_page, 2);
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    Ok(())
}

#[tokio::test]
async fn preload_off_retires_a_preparing_ticket_without_releasing_its_worker_lease_early() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    let DeferredPrediction { cancelled, release, exits, callbacks } = defer_prediction(&mut app, &files).await?;
    let state = app.reading.as_ref().unwrap();
    let generation = state.generation;
    let version = state.version;
    let anchor = state.displayed_anchor(0).unwrap().0;
    app.reading.as_mut().unwrap().next_frame_retry_pending = true;
    app.reading.as_mut().unwrap().next_frame_waiting_for_idle = true;
    app.account_action("preload", "0")?;
    let state = app.reading.as_ref().unwrap();
    assert!(cancelled.load(Ordering::Acquire));
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    assert!(!state.next_frame_retry_pending && !state.next_frame_waiting_for_idle);
    assert_eq!((state.generation, state.version), (generation, version));
    assert_eq!(state.displayed_anchor(0).unwrap().0, anchor);
    assert!(!app.pending.contains_key("reader-prepare-next"));
    assert_eq!(exits.load(Ordering::SeqCst), 0);
    assert_eq!(callbacks.load(Ordering::SeqCst), 0);
    assert!(!app.background_speculative("preload-disabled-lease-check", None,
        Arc::new(AtomicBool::new(false)), || Ok(()), |_, _| {}));
    release.send(()).map_err(|_| anyhow::anyhow!("The disabled prediction worker exited early"))?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while exits.load(Ordering::SeqCst) == 0 { tokio::task::yield_now().await; }
    }).await.context("The disabled prediction worker did not leave its boundary")?;
    app.tick()?;
    assert_eq!(callbacks.load(Ordering::SeqCst), 0);
    assert!(matches!(app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Empty));
    assert_eq!(app.reading.as_ref().unwrap().displayed_anchor(0).unwrap().0, anchor);
    Ok(())
}

#[tokio::test]
async fn a_cancelled_prediction_keeps_its_real_worker_lease_until_exit_and_never_promotes() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    let DeferredPrediction { cancelled, release, exits, callbacks } = defer_prediction(&mut app, &files).await?;
    app.reader_action("turn", "next")?;
    assert!(cancelled.load(Ordering::Acquire));
    assert!(matches!(app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Preparing { .. }));
    assert_eq!(exits.load(Ordering::SeqCst), 0);
    assert_eq!(callbacks.load(Ordering::SeqCst), 0);
    let attempted = Arc::new(AtomicUsize::new(0));
    let executed = attempted.clone();
    assert!(!app.background_speculative("reader-prepare-other", None, Arc::new(AtomicBool::new(false)),
        move || { executed.fetch_add(1, Ordering::SeqCst); Ok(()) }, |_, _| {}));
    assert_eq!(attempted.load(Ordering::SeqCst), 0);
    finish_render(&mut app).await?;
    assert_eq!(app.reading.as_ref().unwrap().displayed_anchor(0).unwrap().0.page_index, 1);
    assert_eq!(exits.load(Ordering::SeqCst), 0);
    release.send(()).map_err(|_| anyhow::anyhow!("The prediction fixture exited early"))?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            app.tick()?;
            if callbacks.load(Ordering::SeqCst) == 1 { return Ok::<(), anyhow::Error>(()); }
            tokio::task::yield_now().await;
        }
    }).await.context("The cancelled prediction did not report its actual exit")??;
    assert_eq!(exits.load(Ordering::SeqCst), 1);
    assert!(matches!(app.reading.as_ref().unwrap().next_frame, NextFrameSlot::Empty));
    assert_eq!(app.reading.as_ref().unwrap().displayed_anchor(0).unwrap().0.page_index, 1);
    Ok(())
}

#[tokio::test]
async fn late_cancelled_prediction_retries_after_delivery_and_prepares_the_new_next_page() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);
    let DeferredPrediction { cancelled, release, exits, callbacks } = defer_prediction(&mut app, &files).await?;
    let generation = app.reading.as_ref().unwrap().generation;
    app.reader_action("turn", "next")?;
    assert!(cancelled.load(Ordering::Acquire));
    finish_render(&mut app).await?;
    let state = app.reading.as_ref().unwrap();
    let anchor = state.displayed_anchor(0).unwrap().0;
    let page = state.page.clone();
    let version = state.version;
    assert_eq!(anchor.page_index, 1);
    assert!(matches!(state.next_frame, NextFrameSlot::Preparing { .. }));
    assert_eq!(exits.load(Ordering::SeqCst), 0);
    assert_eq!(callbacks.load(Ordering::SeqCst), 0);
    app.save_reading_position()?;

    release.send(()).map_err(|_| anyhow::anyhow!("The late prediction worker exited early"))?;
    // Only the normal UI tick delivers the stale result and offers the new
    // prediction. Calling request_next_frame here would conceal a mailbox-lane
    // retry attempted before its old delivery permit is actually released.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            app.tick()?;
            let state = app.reading.as_ref().context("The settled reader disappeared")?;
            assert_eq!(state.generation, generation);
            assert_eq!(state.version, version);
            assert_eq!(state.displayed_anchor(0).unwrap().0, anchor);
            assert_eq!(state.page, page);
            assert!(state.error.is_none());
            if let NextFrameSlot::Ready(frame) = &state.next_frame {
                assert_eq!(frame.key.origin_version, version);
                assert_eq!(frame.key.origin.anchor, anchor);
                assert_eq!(frame.key.target.anchor.page_index, 2);
                assert_eq!(frame.core.anchor(0).page_index, 2);
                assert!(frame.retained_bytes() <= NEXT_FRAME_BYTES);
                assert!(!state.next_frame_retry_pending);
                return Ok::<(), anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    }).await.context("The late prediction did not prepare the new next page after delivery")??;
    assert_eq!(exits.load(Ordering::SeqCst), 1);
    assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    assert_eq!(app.store.load_anchor(&app.account, "prepared-reader-comic")?.unwrap().page_index, 1);
    let sequence = app.sequence;
    for _ in 0..8 { app.tick()?; tokio::task::yield_now().await; }
    assert_eq!(app.sequence, sequence, "A completed deferred opportunity must not keep scheduling work");
    app.close_reader()?;
    assert_eq!(app.reader_resource_snapshot()["prepared_frame_bytes"], 0);
    Ok(())
}

#[tokio::test]
async fn one_prediction_request_waits_for_the_actual_optional_delivery_lane_without_spinning() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, _) = app(directory.path()).await?;
    readable(&mut app);
    let held_key = "prepared-reader-held-delivery";
    app.sequence = app.sequence.checked_add(1).context("The fixture sequence is exhausted")?;
    let (ticket, delivery) = app.jobs.try_begin_with_delivery(app.epoch, app.sequence, held_key)?
        .context("The isolated fixture must reserve its actual optional delivery lane")?;
    let sequence = app.sequence;
    let state = app.reading.as_ref().unwrap();
    let generation = state.generation;
    let version = state.version;
    let anchor = state.displayed_anchor(0).unwrap().0;
    let page = state.page.clone();

    app.request_next_frame();
    let state = app.reading.as_ref().unwrap();
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    assert!(state.next_frame_waiting_for_idle && !state.next_frame_retry_pending);
    assert!(!app.pending.contains_key("reader-prepare-next"));
    assert!(app.reader_blocks_optional_cover_work());
    for _ in 0..8 { app.tick()?; tokio::task::yield_now().await; }
    assert_eq!(app.sequence, sequence, "A retained optional result must not cause repeated admission attempts");
    assert!(app.reading.as_ref().unwrap().next_frame_waiting_for_idle);

    app.invalidate(held_key);
    drop(ticket);
    drop(delivery);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            app.tick()?;
            let state = app.reading.as_ref().context("The waiting reader disappeared")?;
            assert_eq!((state.generation, state.version), (generation, version));
            assert_eq!(state.displayed_anchor(0).unwrap().0, anchor);
            assert_eq!(state.page, page);
            if let NextFrameSlot::Ready(frame) = &state.next_frame {
                assert_eq!(frame.key.target.anchor.page_index, 1);
                assert!(!state.next_frame_waiting_for_idle && !state.next_frame_retry_pending);
                return Ok::<(), anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    }).await.context("The original request did not resume after its delivery lane became idle")??;
    app.close_reader()?;
    Ok(())
}

#[tokio::test]
async fn regular_work_cancels_the_same_version_prediction_and_retries_only_after_idle() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);
    let DeferredPrediction { cancelled, release, exits, callbacks } = defer_prediction(&mut app, &files).await?;
    let state = app.reading.as_ref().unwrap();
    let generation = state.generation;
    let version = state.version;
    let anchor = state.displayed_anchor(0).unwrap().0;
    let page = state.page.clone();
    let (started, did_start) = tokio::sync::oneshot::channel();
    let (release_regular, released_regular) = tokio::sync::oneshot::channel();
    let regular_callbacks = Arc::new(AtomicUsize::new(0));
    let regular_applied = regular_callbacks.clone();
    app.background("reader-render-idle-fixture", move || {
        started.send(()).map_err(|_| anyhow::anyhow!("The regular admission receiver closed"))?;
        released_regular.blocking_recv().context("The regular worker was not released")?;
        Ok(())
    }, move |_, result| {
        assert!(result.is_ok());
        regular_applied.fetch_add(1, Ordering::SeqCst);
    });
    tokio::time::timeout(Duration::from_secs(10), did_start).await
        .context("The regular worker did not acquire its real reservation")?
        .context("The regular worker failed before its admission boundary")?;
    assert!(cancelled.load(Ordering::Acquire), "Ordinary admission must preempt speculative work");
    assert_eq!(app.reading.as_ref().unwrap().version, version);

    release.send(()).map_err(|_| anyhow::anyhow!("The same-version prediction exited early"))?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while callbacks.load(Ordering::SeqCst) == 0 {
            app.tick()?;
            tokio::task::yield_now().await;
        }
        Ok::<(), anyhow::Error>(())
    }).await.context("The cancelled same-version prediction did not deliver its result")??;
    assert_eq!(exits.load(Ordering::SeqCst), 1);
    let state = app.reading.as_ref().unwrap();
    assert!(matches!(state.next_frame, NextFrameSlot::Empty));
    assert!(state.next_frame_retry_pending);
    assert!(app.reader_blocks_optional_cover_work());
    let sequence = app.sequence;
    for _ in 0..8 { app.tick()?; tokio::task::yield_now().await; }
    assert_eq!(app.sequence, sequence, "Busy ticks must observe capacity without retrying admission");
    assert_eq!(regular_callbacks.load(Ordering::SeqCst), 0);

    release_regular.send(()).map_err(|_| anyhow::anyhow!("The regular worker exited early"))?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            app.tick()?;
            let state = app.reading.as_ref().context("The same-version reader disappeared")?;
            assert_eq!((state.generation, state.version), (generation, version));
            assert_eq!(state.displayed_anchor(0).unwrap().0, anchor);
            assert_eq!(state.page, page);
            assert!(state.error.is_none());
            if let NextFrameSlot::Ready(frame) = &state.next_frame {
                assert_eq!(frame.key.origin_version, version);
                assert_eq!(frame.key.origin.anchor, anchor);
                assert_eq!(frame.key.target.anchor.page_index, 1);
                assert!(!state.next_frame_retry_pending && !state.next_frame_waiting_for_idle);
                if regular_callbacks.load(Ordering::SeqCst) == 1 { return Ok::<(), anyhow::Error>(()); }
            }
            tokio::task::yield_now().await;
        }
    }).await.context("Idle capacity did not restore the same-version prediction")??;
    assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    app.close_reader()?;
    Ok(())
}

#[tokio::test]
async fn leaving_the_reader_retires_deferred_intents_and_the_actual_prediction_ticket() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    let DeferredPrediction { cancelled, release, exits, callbacks } = defer_prediction(&mut app, &files).await?;
    let state = app.reading.as_mut().unwrap();
    state.next_frame_retry_pending = true;
    state.next_frame_waiting_for_idle = true;
    app.navigate("account");
    assert_eq!(app.route, "account");
    assert!(app.reading.is_none());
    assert!(cancelled.load(Ordering::Acquire));
    assert!(!app.pending.contains_key("reader-prepare-next"));
    assert!(!app.reader_blocks_optional_cover_work());
    let sequence = app.sequence;
    app.retry_next_frame_after_delivery();
    app.retry_reader_prefetch_after_optional_cover_drain();
    assert_eq!(app.sequence, sequence);
    assert!(app.reading.is_none());
    assert_eq!(exits.load(Ordering::SeqCst), 0);
    release.send(()).map_err(|_| anyhow::anyhow!("The retired prediction exited early"))?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            app.tick()?;
            if exits.load(Ordering::SeqCst) == 1
                && !crate::source::work::speculative_in_flight_for(&cancelled)
                && app.jobs.speculative_delivery_available() { return Ok::<(), anyhow::Error>(()); }
            tokio::task::yield_now().await;
        }
    }).await.context("The retired prediction did not release its actual reservations")??;
    app.tick()?;
    assert!(app.reading.is_none());
    assert_eq!(callbacks.load(Ordering::SeqCst), 0);
    assert!(!app.pending.contains_key("reader-prepare-next"));
    assert_eq!(app.reader_resource_snapshot()["prepared_frame_bytes"], 0);
    Ok(())
}

#[tokio::test]
async fn multi_page_lookahead_prepares_page_two_and_promotes_immediately_on_forward_turn() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, _) = app(directory.path()).await?;
    readable(&mut app);
    app.preferences.preload = 3;
    app.request_next_frame();
    // Wait until N+1 (page 1) is in next_frame AND N+2 (page 2) is in prepared_cache.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            app.tick()?;
            let state = app.reading.as_ref().context("The fixture reader disappeared")?;
            let has_p1 = matches!(&state.next_frame, NextFrameSlot::Ready(f) if f.core.anchor(0).page_index == 1);
            let has_p2 = state.prepared_cache.iter().any(|entry| entry.core.anchor(0).page_index == 2);
            if has_p1 && has_p2 {
                assert!(state.total_prepared_bytes() <= NEXT_FRAME_BYTES);
                return Ok::<(), anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    }).await.context("Lookahead did not prepare both N+1 and N+2")??;
    let p2_ptr = app.reading.as_ref().unwrap().prepared_cache.iter()
        .find(|entry| entry.core.anchor(0).page_index == 2).unwrap()
        .frame.page.pixels.as_bytes().as_ptr();
    // Turn 0 -> 1: consumes N+1 and immediately promotes cached N+2 into next_frame without spawning a worker.
    app.reader_action("turn", "next")?;
    finish_render(&mut app).await?;
    {
        let state = app.reading.as_ref().unwrap();
        assert_eq!(state.presented_core.as_ref().unwrap().anchor(0).page_index, 1);
        let NextFrameSlot::Ready(promoted) = &state.next_frame else {
            anyhow::bail!("Page 2 should be immediately promoted from prepared_cache into next_frame");
        };
        assert_eq!(promoted.core.anchor(0).page_index, 2);
        assert_eq!(promoted.frame.page.pixels.as_bytes().as_ptr(), p2_ptr);
    }
    // Turn 1 -> 2: consumes promoted page 2 directly.
    app.reader_action("turn", "next")?;
    finish_render(&mut app).await?;
    let state = app.reading.as_ref().unwrap();
    assert_eq!(state.presented_core.as_ref().unwrap().anchor(0).page_index, 2);
    assert_eq!(state.page.to_rgb8().unwrap().as_bytes().as_ptr(), p2_ptr);
    app.close_reader()?;
    assert_eq!(app.reader_resource_snapshot()["prepared_frame_bytes"], 0);
    Ok(())
}

#[tokio::test]
async fn outgoing_deferred_luma_page_is_retained_and_reused_on_backward_turn() -> Result<()> {
    let _serial = crate::source::work::process_test_lock().lock().await;
    let directory = tempfile::tempdir()?;
    let (mut app, files) = app(directory.path()).await?;
    readable(&mut app);
    app.preferences.preload = 2;
    let size = {
        let state = app.reading.as_ref().unwrap();
        viewport(&app, state.presented_core.as_ref().unwrap())
    };
    // Prepare page 0 as a deferred-luma raster (matching Kindle direct-frame presentation).
    let mut p0_core = app.reading.as_ref().unwrap().presented_core.clone().unwrap();
    let (p0_outcome, p0_proof) = prepare_reader_frame_profiled_mode_with_proof(
        &mut p0_core, &files, size, (8, 12), &AtomicBool::new(false), None, true,
    );
    let PreparedOutcome::Ready(p0_frame) = p0_outcome? else { anyhow::bail!("Page 0 deferred frame failed"); };
    let p0_luma_ptr = p0_frame.page.pixels.luma_arc().unwrap().as_ptr();
    {
        let state = app.reading.as_mut().unwrap();
        state.page_raster = Some(p0_frame.page);
        state.page = slint::Image::default();
        state.presented_viewport = Some(size);
        state.presented_proof = p0_proof;
        state.metadata = p0_frame.metadata;
        state.last_dark_fraction = Some(p0_frame.dark_fraction);
    }
    // Turn forward 0 -> 1: outgoing page 0 raster should be retained in prepared_cache.
    app.reader_action("turn", "next")?;
    finish_render(&mut app).await?;
    {
        let state = app.reading.as_ref().unwrap();
        assert_eq!(state.presented_core.as_ref().unwrap().anchor(0).page_index, 1);
        let retained = state.prepared_cache.iter().find(|entry| entry.core.anchor(0).page_index == 0)
            .context("Outgoing deferred-luma page 0 should be retained for backward turns")?;
        assert_eq!(retained.frame.page.pixels.luma_arc().unwrap().as_ptr(), p0_luma_ptr);
        assert!(state.total_prepared_bytes() <= NEXT_FRAME_BYTES);
    }
    // Simulate a fresh page-1 ReaderCore whose layout cache does not contain page 0
    // (the real Kindle state after consuming a predicted frame), so `step(false)`
    // leaves `source_y = 1.0` as the backward-entry sentinel.
    {
        let state = app.reading.as_mut().unwrap();
        let settings = state.core.as_ref().unwrap().settings().clone();
        let mut fresh_p1 = ReaderCore::new(index(), settings)?;
        fresh_p1.set_page(1)?;
        state.core = Some(fresh_p1.clone());
        state.presented_core = Some(fresh_p1);
    }
    // Turn backward 1 -> 0: consumes retained page 0 from prepared_cache without re-decoding.
    app.reader_action("turn", "prev")?;
    finish_render(&mut app).await?;
    let state = app.reading.as_ref().unwrap();
    assert_eq!(state.presented_core.as_ref().unwrap().anchor(0).page_index, 0);
    // Page 0 pixels were reused directly from the deferred-luma Arc without re-decoding.
    assert_eq!(state.page_raster.as_ref().unwrap().pixels.luma_arc().unwrap().as_ptr(), p0_luma_ptr);
    // Suspend must clear all cached frames and report 0 prepared bytes.
    app.suspend()?;
    assert_eq!(app.reader_resource_snapshot()["prepared_frame_bytes"], 0);
    app.close_reader()?;
    Ok(())
}
