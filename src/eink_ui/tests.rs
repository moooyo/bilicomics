//! Dual-device KSC (930x1240 / 1860x2480) and KPW6 (636x848 / 1272x1696)
//! `HeadlessBackend` verification suite for the zero-Slint `bilicomics-eink` UI.

use std::time::{Duration, Instant};

use kindle_comic_kit::ReadingMode;
use kindle_eink_ui::{
    AdmissionPolicy, AdmissionRejectReason, DisplayBackend, EinkRuntime, EventLoopCore,
    HeadlessBackend, KeyboardAction, LifecyclePhase, RefreshIntent, Rotation, SurfaceClass,
    TextInputState, ThemeMetrics, TouchEvent,
};
use kindle_hw::orientation::NativePortraitOrientation;
use kindle_hw::profile::DeviceProfile as HwProfile;
use kindle_hw::refresh::RefreshWaveform;
use kindle_hw::refresh_policy::{RefreshPolicyConfig, RefreshPreset};
use kindle_hw::supervisor_protocol::{LaunchMode, SnapshotEpdc, SnapshotPortrait};
use kindle_hw::supervisor_sock::{IpcMessage, IpcMsgType, RecvOutcome, SupervisorSockEndpoint};
use tempfile::TempDir;

use crate::eink_ui::app::{BiliAction, BiliEinkApp};
use crate::eink_ui::bench::{PerfBenchReport, run_perf_benchmark, write_perf_report};
use crate::eink_ui::fonts::load_shared_fonts;
use crate::eink_ui::imaging::{
    encode_preencoded_canvas, next_image_generation, render_qr_image,
};
use crate::eink_ui::state::{
    AppConfig, DetailFilter, ExploreTab, ReaderOverlay, Screen, ShelfFilter,
};
use crate::eink_ui::ShelfSort;
use crate::platform::DeviceProfile;
use crate::reader::{FitMode, PageDirection, SpatialDither};

fn make_runtime(
    profile: DeviceProfile,
    data_dir: &std::path::Path,
) -> EinkRuntime<BiliEinkApp, HeadlessBackend> {
    let hw = profile.to_hw();
    let backend = match hw {
        HwProfile::Scribe => HeadlessBackend::new_ksc(),
        HwProfile::Paperwhite6 => HeadlessBackend::new_kpw6(),
        other => HeadlessBackend::new_for_profile(other, Rotation::Deg0, false),
    };
    let geom = backend.geometry();
    let theme = ThemeMetrics::for_profile(hw, false);
    let config = AppConfig {
        data_dir: data_dir.to_path_buf(),
        device: profile,
        demo: true,
        offline: true,
        initial_screen: Screen::Shelf,
    };
    let app = BiliEinkApp::new(config, geom);
    EinkRuntime::new(app, backend, theme).with_refresh_policy(RefreshPolicyConfig {
        preset: RefreshPreset::Normal,
        reader_full_every: 12,
        ..RefreshPolicyConfig::default()
    })
}

#[test]
fn dual_device_all_screens_satisfy_min_touch_targets_and_binary_du_audit() {
    for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
        let tmp = TempDir::new().unwrap();
        let mut rt = make_runtime(profile, tmp.path());

        let first_comic = rt.app().core.comics[0].id.clone();

        // 1. Shelf + filter chips + sort popover.
        let _ = rt.render_frame(RefreshIntent::Auto).unwrap();
        rt.backend().assert_min_touch_targets(rt.arena());

        for filter in [
            ShelfFilter::Reading,
            ShelfFilter::Downloaded,
            ShelfFilter::Favorites,
            ShelfFilter::All,
        ] {
            let _ = rt.dispatch(BiliAction::SetShelfFilter(filter)).unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
        }

        let _ = rt.dispatch(BiliAction::ToggleSortPopover).unwrap();
        rt.backend().assert_min_touch_targets(rt.arena());
        let _ = rt.dispatch(BiliAction::SetShelfSort(ShelfSort::Title)).unwrap();
        rt.backend().assert_min_touch_targets(rt.arena());

        // 2. Recommend & Rank tabs.
        let _ = rt.dispatch(BiliAction::Navigate(Screen::Explore)).unwrap();
        rt.backend().assert_min_touch_targets(rt.arena());
        for tab in [ExploreTab::Hot, ExploreTab::Completed, ExploreTab::New] {
            let _ = rt.dispatch(BiliAction::SetExploreTab(tab)).unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
        }

        let _ = rt.dispatch(BiliAction::Navigate(Screen::Rank)).unwrap();
        rt.backend().assert_min_touch_targets(rt.arena());
        for tab in [ExploreTab::Hot, ExploreTab::New, ExploreTab::Completed] {
            let _ = rt.dispatch(BiliAction::SetRankTab(tab)).unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
        }

        // 3. Search + touch keyboard.
        let _ = rt.dispatch(BiliAction::Navigate(Screen::Search)).unwrap();
        rt.backend().assert_min_touch_targets(rt.arena());

        // 4. Comic Detail + filters + synopsis modal + batch cache mode.
        let _ = rt.dispatch(BiliAction::OpenDetail(first_comic.clone())).unwrap();
        rt.backend().assert_min_touch_targets(rt.arena());
        for filter in [DetailFilter::Unread, DetailFilter::Cached, DetailFilter::All] {
            let _ = rt.dispatch(BiliAction::SetDetailFilter(filter)).unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
        }
        let _ = rt.dispatch(BiliAction::ToggleDetailBatchMode).unwrap();
        rt.backend().assert_min_touch_targets(rt.arena());
        let _ = rt.dispatch(BiliAction::ToggleDetailBatchMode).unwrap();

        // 5. Manga Reader + Chrome + comic chapter strip + Display/Comic panels + TOC drawer.
        let _ = rt
            .dispatch(BiliAction::OpenReader {
                comic_id: first_comic,
                episode_index: Some(0),
            })
            .unwrap();
        rt.backend().assert_min_touch_targets(rt.arena());

        let _ = rt.dispatch(BiliAction::ReaderToggleChrome).unwrap();
        rt.backend().assert_min_touch_targets(rt.arena());

        for overlay in [
            ReaderOverlay::Episodes,
            ReaderOverlay::Settings,
            ReaderOverlay::Frontlight,
            ReaderOverlay::RefreshPolicy,
            ReaderOverlay::None,
        ] {
            let _ = rt.dispatch(BiliAction::ReaderSetOverlay(overlay)).unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
        }

        // 6. Downloads, QR Login, Settings (+ groups & dialogs), Sleep Cover.
        for screen in [Screen::Downloads, Screen::QrLogin, Screen::Settings] {
            let _ = rt.dispatch(BiliAction::Navigate(screen)).unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
        }
        for grp in 0..6 {
            let _ = rt.dispatch(BiliAction::SelectSettingsGroup(grp)).unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
        }
        let _ = rt.dispatch(BiliAction::OpenTapZonesDialog).unwrap();
        rt.backend().assert_min_touch_targets(rt.arena());
        let _ = rt.dispatch(BiliAction::CloseSettingsDialogs).unwrap();

        let _ = rt.dispatch(BiliAction::Navigate(Screen::Sleep)).unwrap();
        rt.backend().assert_min_touch_targets(rt.arena());

        rt.backend().assert_du_updates_strictly_binary();
    }
}

#[test]
fn manga_photoraw_enforces_4px_alignment_gc16_and_preencoded_fast_path() {
    for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
        let tmp = TempDir::new().unwrap();
        let mut rt = make_runtime(profile, tmp.path());
        let first_comic = rt.app().core.comics[0].id.clone();

        let _ = rt.render_frame(RefreshIntent::Auto).unwrap();
        let _ = rt
            .dispatch(BiliAction::OpenReader {
                comic_id: first_comic,
                episode_index: Some(0),
            })
            .unwrap();

        // Active page MUST be PhotoRaw and carry a matching preencoded_spec.
        let page_ref = rt
            .app()
            .current_page_image
            .as_ref()
            .expect("reader page image");
        assert_eq!(page_ref.class, SurfaceClass::PhotoRaw);
        let spec = page_ref
            .preencoded_spec
            .expect("manga page must be pre-encoded for zero-copy scanout");
        let geom = rt.backend().geometry();
        assert_eq!(spec.width, geom.fb_width);
        assert_eq!(spec.height, geom.fb_height);
        assert_eq!(spec.rotation, geom.rotation.degrees());
        assert_eq!(spec.invert, geom.inverted_gray8);

        // Verify exact bit-for-bit zero-copy scanout on the framebuffer.
        assert_eq!(rt.backend().pixels(), page_ref.pixels.as_ref());

        // Turn 4 pages and verify GC16 non-flashing + 4px alignment on every rect.
        for _ in 0..4 {
            let plan = rt.dispatch(BiliAction::ReaderNextPage).unwrap();
            assert_eq!(plan.waveform, RefreshWaveform::Gc16);
            assert!(!plan.flashing);
            assert_eq!(plan.max_class, SurfaceClass::PhotoRaw);
            for rect in plan.active_rects() {
                assert_eq!(rect.x % 4, 0, "rect.x not 4px aligned: {rect:?}");
                assert_eq!(rect.y % 4, 0, "rect.y not 4px aligned: {rect:?}");
                assert_eq!(rect.width % 4, 0, "rect.width not 4px aligned: {rect:?}");
                assert_eq!(rect.height % 4, 0, "rect.height not 4px aligned: {rect:?}");
            }
        }

        // Verify FitMode / SpatialDither switching re-encodes cleanly.
        let _ = rt.dispatch(BiliAction::SetFitMode(FitMode::Width)).unwrap();
        let _ = rt
            .dispatch(BiliAction::SetSpatialDither(SpatialDither::FloydSteinberg))
            .unwrap();
        let _ = rt
            .dispatch(BiliAction::SetSpatialDither(SpatialDither::Off))
            .unwrap();
        assert!(rt.app().current_page_image.as_ref().unwrap().preencoded_spec.is_some());

        // Verify RTL vs LTR tap direction.
        let before = rt.app().reader.as_ref().unwrap().page_index;
        let _ = rt
            .dispatch(BiliAction::SetPageDirection(PageDirection::RightToLeft))
            .unwrap();
        // Tap left third in RTL mode advances to next page.
        let _ = rt.tap(40, (rt.theme().logical_height / 2) as i32).unwrap();
        assert_eq!(rt.app().reader.as_ref().unwrap().page_index, before + 1);

        // Switch to LTR: tap left third goes back one page.
        let _ = rt
            .dispatch(BiliAction::SetPageDirection(PageDirection::LeftToRight))
            .unwrap();
        let _ = rt.tap(40, (rt.theme().logical_height / 2) as i32).unwrap();
        assert_eq!(rt.app().reader.as_ref().unwrap().page_index, before);
    }

    // Also verify rotated Deg90 + Y8INV pre-encoded fast path roundtrip.
    let fb_w = 32u32;
    let fb_h = 24u32;
    let cw = fb_h;
    let ch = fb_w;
    let upright: Vec<u8> = (0..(cw * ch) as usize)
        .map(|i| ((i * 13) & 0xFF) as u8)
        .collect();
    let pre = encode_preencoded_canvas(
        &upright,
        cw,
        ch,
        fb_w,
        fb_h,
        Rotation::Deg90,
        true,
        next_image_generation(),
        SurfaceClass::PhotoRaw,
    );
    let mut fb = vec![0u8; (fb_w * fb_h) as usize];
    let mut surf = kindle_eink_ui::PhysicalSurface::new(
        &mut fb,
        fb_w,
        fb_h,
        fb_w as usize,
        Rotation::Deg90,
        true,
    );
    let dst = kindle_eink_ui::RectI32::new(0, 0, cw as i32, ch as i32);
    let src_crop = kindle_eink_ui::RectI32::new(0, 0, fb_w as i32, fb_h as i32);
    surf.blit_image(dst, src_crop, dst, &pre);
    // Spot check canonical luma at corner (0, 0) before releasing borrow.
    assert_eq!(surf.get_luma(0, 0), Some(upright[0]));
    assert_eq!(fb, pre.pixels.as_ref());
}

#[test]
fn reader_chrome_toggle_dirty_under_25_percent_and_restores_exact_manga_pixels() {
    for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
        let tmp = TempDir::new().unwrap();
        let mut rt = make_runtime(profile, tmp.path());
        let first_comic = rt.app().core.comics[0].id.clone();

        let _ = rt.render_frame(RefreshIntent::Auto).unwrap();
        let _ = rt
            .dispatch(BiliAction::OpenReader {
                comic_id: first_comic,
                episode_index: Some(0),
            })
            .unwrap();
        let baseline = rt.backend().pixels().to_vec();
        let (phys_w, phys_h) = rt.backend().geometry().canvas_size();

        // Center tap opens reader chrome (reader_header + reader_toolbar).
        // Per-region EPDC waveform scheduling partitions each chrome band into
        // class-homogeneous disjoint DamageRegions (never touching the center manga band).
        let cx = (rt.theme().logical_width / 2) as i32;
        let cy = (rt.theme().logical_height / 2) as i32;
        let open_plan = rt.tap(cx, cy).unwrap().expect("chrome open plan");
        assert!(rt.app().reader_chrome_visible);
        let active_regions = open_plan.active_regions();
        assert!(
            active_regions.len() >= 2 && active_regions.len() <= kindle_eink_ui::MAX_DAMAGE_RECTS,
            "expected at least top and bottom chrome regions, got {}",
            active_regions.len()
        );
        let mid_y_i32 = (phys_h / 2) as i32;
        assert!(
            active_regions.iter().any(|r| r.rect.y < (phys_h as i32) / 4),
            "expected damage region in top chrome band"
        );
        assert!(
            active_regions
                .iter()
                .any(|r| r.rect.y + r.rect.height as i32 > (phys_h as i32) * 3 / 4),
            "expected damage region in bottom chrome band"
        );
        assert!(
            active_regions
                .iter()
                .all(|r| r.rect.y + r.rect.height as i32 <= mid_y_i32 || r.rect.y > mid_y_i32),
            "chrome open regions must not overlap center manga band: {active_regions:?}"
        );
        // KS1 chrome + strip fits well under 25%; KPW6 chrome + status bar + comic strip
        // is 204px logical (<= 212px P12 budget), which aligns to 480/1696 = 28.3% at 64px tiles.
        let max_dirty = if profile.is_scribe() { 0.25 } else { 0.30 };
        assert!(
            open_plan.dirty_ratio(phys_w, phys_h) < max_dirty,
            "chrome open dirty ratio {:.3} >= {max_dirty} on {:?}",
            open_plan.dirty_ratio(phys_w, phys_h),
            profile
        );

        // Center manga band must be bit-for-bit untouched.
        let mid_y = (phys_h / 2) as usize;
        for x in (64..(phys_w as usize - 64)).step_by(29) {
            let idx = mid_y * (phys_w as usize) + x;
            assert_eq!(rt.backend().pixels()[idx], baseline[idx]);
        }

        // Center tap closes reader chrome and restores exact baseline manga pixels.
        let close_plan = rt.tap(cx, cy).unwrap().expect("chrome close plan");
        assert!(!rt.app().reader_chrome_visible);
        assert_eq!(close_plan.waveform, RefreshWaveform::Gc16);
        assert!(
            close_plan.dirty_ratio(phys_w, phys_h) < max_dirty,
            "chrome close dirty ratio {:.3} >= {max_dirty} on {:?}",
            close_plan.dirty_ratio(phys_w, phys_h),
            profile
        );
        assert_eq!(rt.backend().pixels(), baseline.as_slice());
        rt.backend().assert_du_updates_strictly_binary();
    }
}

#[test]
fn fast_press_and_qr_code_pass_strict_du_binary_audit() {
    let qr = render_qr_image(
        "https://manga.bilibili.com/login?client=bilicomics-eink&audit=1",
        5,
        2,
        next_image_generation(),
    )
    .expect("render QR image");
    assert_eq!(qr.class, SurfaceClass::Binary);
    assert!(
        qr.pixels.iter().all(|&b| b == 0x00 || b == 0xFF),
        "QR pixels must be strictly binary 0x00/0xFF"
    );

    // 1. QR Login screen: press "Refresh QR" and verify strict DU binary audit.
    let tmp = TempDir::new().unwrap();
    let mut rt = make_runtime(DeviceProfile::Paperwhite6, tmp.path());
    let _ = rt.render_frame(RefreshIntent::Auto).unwrap();
    let _ = rt.dispatch(BiliAction::Navigate(Screen::QrLogin)).unwrap();

    let hb = rt
        .arena()
        .hit_boxes()
        .iter()
        .find(|h| h.action == BiliAction::RefreshQr)
        .expect("Refresh QR button hit box")
        .touch_rect;
    let px = hb.x + hb.w / 2;
    let py = hb.y + hb.h / 2;

    let press_plan = rt
        .handle_touch(TouchEvent::Down {
            x: px,
            y: py,
            time_ms: 10,
        })
        .unwrap()
        .expect("FastPress highlight frame");
    assert!(!press_plan.flashing);
    assert!(
        matches!(press_plan.waveform, RefreshWaveform::Du | RefreshWaveform::Gl16),
        "expected DU or grayscale-protected GL16 on FastPress, got {:?}",
        press_plan.waveform
    );

    let _ = rt
        .handle_touch(TouchEvent::Up {
            x: px,
            y: py,
            time_ms: 70,
        })
        .unwrap();
    assert_eq!(rt.app().core.qr_revision, 2);
    rt.backend().assert_du_updates_strictly_binary();

    // 2. Verify a strictly binary FastPress button on Downloads routes directly to
    //    RefreshWaveform::Du and passes `assert_du_updates_strictly_binary()`.
    let mut rt_ksc = make_runtime(DeviceProfile::Scribe, tmp.path());
    let _ = rt_ksc.render_frame(RefreshIntent::Auto).unwrap();
    let _ = rt_ksc
        .dispatch(BiliAction::Navigate(Screen::Downloads))
        .unwrap();
    let clear_hb = rt_ksc
        .arena()
        .hit_boxes()
        .iter()
        .find(|h| h.action == BiliAction::ClearImageCache)
        .expect("Clear Image Cache hit box")
        .touch_rect;
    let du_plan = rt_ksc
        .handle_touch(TouchEvent::Down {
            x: clear_hb.x + clear_hb.w / 2,
            y: clear_hb.y + clear_hb.h / 2,
            time_ms: 20,
        })
        .unwrap()
        .expect("binary FastPress frame");
    assert!(!du_plan.flashing);
    assert_eq!(du_plan.waveform, RefreshWaveform::Du);
    rt_ksc.backend().assert_du_updates_strictly_binary();
}

#[test]
fn search_text_input_admission_and_pinyin_ime_touch_keyboard() {
    // 1. Direct AdmissionPolicy byte & scalar enforcement without state corruption.
    let mut state =
        TextInputState::new("Search").with_policy(AdmissionPolicy::search_query(9, 4));
    assert!(state.insert_str("\u{4f60}\u{597d}").is_ok()); // 6 bytes, 2 scalars
    let err = state.insert_str("\u{4e16}\u{754c}").unwrap_err(); // 12 bytes > 9
    assert!(matches!(err, AdmissionRejectReason::ExceedsByteLimit { .. }));
    assert_eq!(state.text(), "\u{4f60}\u{597d}", "rejected insert must not mutate text");

    // 2. Full Search screen + touch_keyboard + bundled Pinyin dictionary.
    let tmp = TempDir::new().unwrap();
    let mut rt = make_runtime(DeviceProfile::Scribe, tmp.path());
    let _ = rt.render_frame(RefreshIntent::Auto).unwrap();
    let _ = rt.dispatch(BiliAction::Navigate(Screen::Search)).unwrap();
    assert!(rt.app().ime.is_open());

    let _ = rt
        .dispatch(BiliAction::ImeKey(KeyboardAction::Char('n')))
        .unwrap();
    let _ = rt
        .dispatch(BiliAction::ImeKey(KeyboardAction::Char('i')))
        .unwrap();
    assert_eq!(rt.app().ime.input.composition, "ni");

    // Locate candidate U+4F60 rendered on touch_keyboard and tap it.
    let cand_hb = rt
        .arena()
        .hit_boxes()
        .iter()
        .find(|hb| {
            hb.action
                == BiliAction::ImeKey(KeyboardAction::PickCandidate("\u{4f60}".to_owned()))
        })
        .expect("Pinyin candidate U+4F60 hit box on touch_keyboard")
        .touch_rect;
    let _ = rt
        .tap(cand_hb.x + cand_hb.w / 2, cand_hb.y + cand_hb.h / 2)
        .unwrap();
    assert_eq!(rt.app().search_input.text(), "\u{4f60}");
    assert!(rt.app().ime.input.composition.is_empty());

    // Submit closes IME and preserves committed text.
    let _ = rt
        .dispatch(BiliAction::ImeKey(KeyboardAction::Submit))
        .unwrap();
    assert!(!rt.app().ime.is_open());
    assert_eq!(rt.app().search_input.text(), "\u{4f60}");
    rt.backend().assert_min_touch_targets(rt.arena());
    rt.backend().assert_du_updates_strictly_binary();
}

#[test]
fn supervisor_sock_endpoint_sleep_cover_and_wake_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let rt = make_runtime(DeviceProfile::Scribe, tmp.path());
    let (sup, app_sock) = SupervisorSockEndpoint::pair().unwrap();

    let mut core = EventLoopCore::new(rt)
        .unwrap()
        .with_sleep_cover_hook(|runtime, allow_cover| {
            if allow_cover && runtime.app().core.prefs.sleep_cover_enabled {
                let prev = runtime.app().screen;
                runtime.app_mut().return_screen = prev;
                runtime.app_mut().screen = Screen::Sleep;
                let _ = runtime.render_frame(RefreshIntent::CleanFlash)?;
                runtime.app_mut().screen = prev;
                Ok(true)
            } else {
                Ok(false)
            }
        });

    core.render_initial_frame().unwrap();

    // 1. HelloSnapshot.
    let hello = IpcMessage::hello_snapshot(
        7,
        SnapshotEpdc::Y8,
        SnapshotPortrait::Direction(NativePortraitOrientation::Up),
        0,
        LaunchMode::Normal,
        false,
    );
    sup.send(&hello).unwrap();
    let RecvOutcome::Message(rx_hello) = app_sock
        .recv_timeout(Some(Duration::from_secs(1)))
        .unwrap()
    else {
        panic!("expected HelloSnapshot");
    };
    assert!(core.handle_supervisor_message(&rx_hello).unwrap().is_none());
    assert_eq!(core.supervisor_generation(), 7);

    // 2. SleepReq renders sleep_screen cover, silences touch, sends SleepAck.
    sup.send(&IpcMessage::sleep_req(7, 2, true)).unwrap();
    let RecvOutcome::Message(rx_sleep) = app_sock
        .recv_timeout(Some(Duration::from_secs(1)))
        .unwrap()
    else {
        panic!("expected SleepReq");
    };
    let sleep_ack = core
        .handle_supervisor_message(&rx_sleep)
        .unwrap()
        .expect("SleepAck");
    assert_eq!(sleep_ack.msg_type, IpcMsgType::SleepAck);
    assert!(sleep_ack.cover_presented() && sleep_ack.is_ok());
    assert_eq!(core.phase(), LifecyclePhase::Sleeping);

    // Touch events while sleeping MUST be ignored.
    assert!(
        core.handle_touch(TouchEvent::Down {
            x: 100,
            y: 100,
            time_ms: 10,
        })
        .unwrap()
        .is_none()
    );

    // 3. WakeReq keeps Deg0 inside hardware-rotated fb0 + applies Y8Inv, restores Shelf screen, forces CleanFlash.
    let wake = IpcMessage::wake_req(
        7,
        2,
        Some((
            SnapshotEpdc::Y8Inv,
            SnapshotPortrait::Direction(kindle_hw::orientation::NativePortraitOrientation::Down),
            1,
        )),
    );
    sup.send(&wake).unwrap();
    let RecvOutcome::Message(rx_wake) = app_sock
        .recv_timeout(Some(Duration::from_secs(1)))
        .unwrap()
    else {
        panic!("expected WakeReq");
    };
    let wake_ack = core
        .handle_supervisor_message(&rx_wake)
        .unwrap()
        .expect("WakeAck");
    assert_eq!(wake_ack.msg_type, IpcMsgType::WakeAck);
    assert!(wake_ack.is_ok());
    assert_eq!(core.phase(), LifecyclePhase::Active);
    assert_eq!(core.runtime().app().screen, Screen::Shelf);
    assert_eq!(core.runtime().backend().geometry().rotation, Rotation::Deg0);
    assert!(core.runtime().backend().geometry().inverted_gray8);

    // 4. Clean quit builds OrdinaryExit.
    core.runtime_mut().dispatch(BiliAction::Quit).unwrap();
    assert!(core.should_quit());
    let exit_msg = core.build_ordinary_exit();
    assert_eq!(exit_msg.msg_type, IpcMsgType::OrdinaryExit);
    assert_eq!(exit_msg.generation, 7);
}

#[test]
fn shared_asset_store_fonts_dedup_mmap_and_skrifa_cjk_raster() {
    let tmp = TempDir::new().unwrap();
    let shared_root = tmp.path().join("kindle-shared");
    let data_dir = tmp.path().join("data");

    let (mut reg1, rep1) = load_shared_fonts(&data_dir, Some(&shared_root));
    assert!(!rep1.using_fallback, "expected real SkrifaFace from SharedAssetStore");
    assert!(rep1.sans_path.as_ref().is_some_and(|p| p.is_file()));
    assert!(!rep1.sans_reused);

    // Rasterize CJK & ASCII glyphs via FontRegistry + GlyphAtlas.
    let bmp_a = reg1
        .glyph(kindle_eink_ui::FontFamily::Sans, 32.0, 'A')
        .expect("glyph A");
    assert!(bmp_a.width > 0 && bmp_a.height > 0);
    let bmp_cjk = reg1
        .glyph(kindle_eink_ui::FontFamily::Sans, 32.0, '\u{4e2d}')
        .expect("CJK glyph U+4E2D");
    assert!(bmp_cjk.width > 0 && bmp_cjk.height > 0);

    // Second load MUST hit O(1) deduplication preserving the exact shared file.
    let (_reg2, rep2) = load_shared_fonts(&data_dir, Some(&shared_root));
    assert!(rep2.sans_reused, "second load should reuse shared font inode");
    assert_eq!(rep2.sans_path, rep1.sans_path);
}

#[test]
fn perf_benchmark_measures_first_screen_and_six_non_flashing_page_turns() {
    for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
        let tmp = TempDir::new().unwrap();
        let mut rt = make_runtime(profile, tmp.path());
        let report = run_perf_benchmark(&mut rt, "headless", Instant::now()).unwrap();
        assert!(
            !report.first_screen_flashing,
            "FastFirstScreen must be non-flashing on {:?}",
            profile
        );
        assert!(
            matches!(report.first_screen_waveform.as_str(), "Du" | "Gl16"),
            "expected non-flashing Du or Gl16 first-screen waveform on {:?}, got {}",
            profile,
            report.first_screen_waveform
        );
        assert_eq!(report.page_turns_ms.len(), 6);
        assert!(!report.prewarmed_before_bench, "benchmark must never prewarm before turn 0");
        assert!(report.all_non_flashing);
        assert!(report.all_gc16_aligned_4px);
        let max_dirty = if profile.is_scribe() { 0.25 } else { 0.30 };
        assert!(
            report.chrome_toggle_dirty_ratio < max_dirty,
            "chrome_toggle_dirty_ratio {:.3} >= {max_dirty} on {:?}",
            report.chrome_toggle_dirty_ratio,
            profile
        );

        let out_json = tmp.path().join("bench.json");
        write_perf_report(&out_json, &report).unwrap();
        let parsed: PerfBenchReport =
            serde_json::from_str(&std::fs::read_to_string(&out_json).unwrap()).unwrap();
        assert!(!parsed.first_screen_flashing);
        assert!(!parsed.prewarmed_before_bench);
        assert_eq!(parsed.page_turns_ms.len(), 6);
        assert_eq!(parsed.app, "bilicomics");
    }
}

#[test]
fn comic_kit_modes_zoom_dark_mode_and_live_policy_updates() {
    let tmp = TempDir::new().unwrap();
    let mut rt = make_runtime(DeviceProfile::Scribe, tmp.path());
    let first_comic = rt.app().core.comics[0].id.clone();

    let _ = rt.render_frame(RefreshIntent::Auto).unwrap();
    let _ = rt
        .dispatch(BiliAction::OpenReader {
            comic_id: first_comic,
            episode_index: Some(0),
        })
        .unwrap();

    for mode in [
        ReadingMode::RightToLeft,
        ReadingMode::LeftToRight,
        ReadingMode::VerticalStrip,
        ReadingMode::DoubleSpread,
        ReadingMode::PanelSplit,
    ] {
        let _ = rt.dispatch(BiliAction::SetReadingMode(mode)).unwrap();
        assert_eq!(rt.app().reader_ctrl.mode(), mode);
        assert!(rt.app().current_page_image.is_some());
    }

    let _ = rt.dispatch(BiliAction::SetReadingMode(ReadingMode::RightToLeft)).unwrap();
    let _ = rt.dispatch(BiliAction::SetZoom(200)).unwrap();
    assert!(rt.app().reader_ctrl.zoom_pan.is_zoomed());
    let _ = rt.dispatch(BiliAction::SetZoom(100)).unwrap();
    assert!(!rt.app().reader_ctrl.zoom_pan.is_zoomed());

    // Live dark mode, frontlight, and refresh policy commands wire cleanly.
    let _ = rt.dispatch(BiliAction::ToggleDarkMode).unwrap();
    assert!(rt.app().core.prefs.dark_mode);
    assert!(rt.theme().dark_surface);
    let _ = rt.dispatch(BiliAction::SetFrontlightPreset(14, 10)).unwrap();
    assert_eq!(rt.app().core.prefs.brightness, 14);
    assert_eq!(rt.app().core.prefs.warmth, 10);
    let _ = rt.dispatch(BiliAction::SetRefreshPreset(RefreshPreset::Fast)).unwrap();
    assert_eq!(rt.app().core.prefs.refresh_preset, RefreshPreset::Fast);
}

#[test]
fn batched_image_token_windowing_prioritizes_neighbors_and_batches_8_to_16_pages() {
    use crate::eink_ui::backend_worker::{IMAGE_TOKEN_BATCH_WINDOW, plan_online_fetch_windows};

    assert!((8..=16).contains(&IMAGE_TOKEN_BATCH_WINDOW));

    // 28-page episode starting at page 3 with pages 4 and 10 already cached.
    let mut cached = vec![false; 28];
    cached[4] = true;
    cached[10] = true;

    let windows = plan_online_fetch_windows(3, 28, &cached, IMAGE_TOKEN_BATCH_WINDOW);
    assert_eq!(windows.len(), 2, "24 uncached forward+prev pages fit in 2 windows of 12");
    assert_eq!(windows[0].len(), 12);
    // Strict priority order: current(3) > +2(5, since +1(4) cached) > -1(2) > forward(6,7,8,9,11,...)
    assert_eq!(&windows[0][..5], &[3, 5, 2, 6, 7]);
    assert!(!windows[0].contains(&4), "already-cached page 4 must be skipped");
    assert!(!windows[0].contains(&10), "already-cached page 10 must be skipped");
    assert!(!windows[1].contains(&4));
    assert!(!windows[1].contains(&10));
    assert_eq!(windows[0].len() + windows[1].len(), 24);
}

#[test]
fn incremental_register_online_page_preserves_cached_neighbors() {
    use crate::eink_ui::imaging::MangaImagePipeline;

    let tmp = TempDir::new().unwrap();
    let geom = HeadlessBackend::new_kpw6().geometry();
    let mut pipe = MangaImagePipeline::new(
        tmp.path().join("thumbs"),
        geom,
        FitMode::Page,
        SpatialDither::Bayer8,
        false,
        false,
    );

    // Prepare 3 real PNG page files on disk.
    let make_png = |name: &str, luma: u8| -> std::path::PathBuf {
        let p = tmp.path().join(name);
        let img = image::GrayImage::from_pixel(120, 180, image::Luma([luma]));
        img.save(&p).unwrap();
        p
    };
    let p0 = make_png("p0.png", 40);
    let p1 = make_png("p1.png", 120);
    let p2 = make_png("p2.png", 200);
    let p0_updated = make_png("p0_real.png", 20);

    // Online episode: page 1 and 2 already downloaded, page 0 initially pending (`None`).
    pipe.set_episode_with_mode("ep-100", vec![None, Some(p1), Some(p2)], 3, 1, false);
    let (_, prep1, _) = pipe.acquire_page(1, 3);
    let (_, prep2, _) = pipe.acquire_page(2, 3);
    assert!(prep1.is_some());
    assert!(prep2.is_some());
    assert!(pipe.is_page_warm(1));
    assert!(pipe.is_page_warm(2));
    assert!(!pipe.is_page_warm(0), "pending online page must not poison prefetch cache");

    // Register newly downloaded page 0: neighbors 1 and 2 MUST remain warm!
    pipe.register_online_page("ep-100", 0, p0, 0, 3);
    assert!(pipe.is_page_warm(1), "neighbor page 1 must stay cached after register_online_page");
    assert!(pipe.is_page_warm(2), "neighbor page 2 must stay cached after register_online_page");

    let (_, prep0, _) = pipe.acquire_page(0, 3);
    assert!(prep0.is_some());
    assert!(pipe.is_page_warm(0));

    // Re-registering an already-cached slot (page 0) replaces only page 0 without evicting 1 & 2.
    pipe.register_online_page("ep-100", 0, p0_updated, 0, 3);
    assert!(pipe.is_page_warm(1), "neighbor page 1 must survive single-page replacement");
    assert!(pipe.is_page_warm(2), "neighbor page 2 must survive single-page replacement");
    let (_, replaced0, was_warm) = pipe.acquire_page(0, 3);
    assert!(was_warm);
    assert!(replaced0.is_some());
}

#[test]
fn online_pages_disk_quota_evicts_oldest_unprotected_files_lru() {
    use std::time::SystemTime;
    use crate::eink_ui::backend_worker::enforce_online_pages_quota;

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("online-pages");
    let ep_old = root.join("ep-old");
    let ep_new = root.join("ep-new");
    std::fs::create_dir_all(&ep_old).unwrap();
    std::fs::create_dir_all(&ep_new).unwrap();

    let now = SystemTime::now();
    let write_aged = |path: &std::path::Path, size: usize, secs_ago: u64| {
        std::fs::write(path, vec![0xABu8; size]).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        let _ = f.set_modified(now - Duration::from_secs(secs_ago));
    };

    let f1 = ep_old.join("p-0000.img");
    let f2 = ep_old.join("p-0001.img");
    let f3 = ep_new.join("p-0000.img");
    let f4 = ep_new.join("p-0001.img");
    write_aged(&f1, 1024, 300); // oldest -> evict
    write_aged(&f2, 1024, 200); // 2nd oldest -> evict
    write_aged(&f3, 1024, 100); // keep
    write_aged(&f4, 1024, 10);  // newest + protected -> keep

    // Total 4096 bytes; cap at 2048 bytes -> must evict f1 and f2, remove empty ep-old dir.
    let evicted = enforce_online_pages_quota(&root, 2048, &[f4.as_path()]);
    assert_eq!(evicted, 2);
    assert!(!f1.exists());
    assert!(!f2.exists());
    assert!(!ep_old.exists(), "empty episode dir should be cleaned up after LRU eviction");
    assert!(f3.exists());
    assert!(f4.exists());
}

#[test]
fn vertical_strip_compositor_preserves_tall_webtoon_aspect_and_double_spread_composes() {
    use std::sync::Arc;
    use kindle_imaging::SpreadOrder;
    use crate::eink_ui::imaging::MangaImagePipeline;

    let tmp = TempDir::new().unwrap();
    let geom = kindle_eink_ui::SurfaceGeometry {
        fb_width: 200,
        fb_height: 300,
        stride: 200,
        rotation: Rotation::Deg0,
        inverted_gray8: false,
        scale_factor: 1,
    };
    let pipe = MangaImagePipeline::new(
        tmp.path().join("thumbs"),
        geom,
        FitMode::Page,
        SpatialDither::Off,
        false,
        false,
    );

    // Two tall webtoon strips: 100x400 (E-ink luma 51) and 200x500 (E-ink luma 204).
    // Scaled proportionally to viewport width 200 -> heights 800 + 500 = 1300 (never crushed to 300!).
    let tile0: Arc<[u8]> = Arc::from(vec![51u8; 100 * 400]);
    let tile1: Arc<[u8]> = Arc::from(vec![204u8; 200 * 500]);

    // Viewport [650..950) spans exact seam at y = 800:
    // top 150 rows come from tile 0 (51), bottom 150 rows come from tile 1 (204).
    let (frame, total_h) = pipe
        .compose_vertical_strip_tiles(&[(tile0, 100, 400), (tile1, 200, 500)], 650)
        .expect("compose vertical strip");
    assert_eq!(total_h, 1300, "tall webtoon must preserve width-proportional aspect height");
    assert_eq!(frame.class, SurfaceClass::PhotoRaw);
    assert_eq!(frame.pixels.len(), 200 * 300);
    assert!(
        frame.pixels[..150 * 200].iter().all(|&p| p == 51),
        "top half above seam must come from tile 0"
    );
    assert!(
        frame.pixels[150 * 200..].iter().all(|&p| p == 204),
        "bottom half below seam must come from tile 1"
    );

    // Also verify DoubleSpreadComposer wide-spread splitting in RTL order.
    let mut wide = vec![0u8; 400 * 300];
    for y in 0..300 {
        for x in 0..200 {
            wide[y * 400 + x] = 68;
        }
        for x in 200..400 {
            wide[y * 400 + x] = 187;
        }
    }
    let [first_rtl, second_rtl] = pipe
        .split_wide_spread_halves(&wide, 400, 300, SpreadOrder::Rtl)
        .expect("split wide spread");
    assert!(first_rtl.pixels.iter().all(|&p| p == 187));
    assert!(second_rtl.pixels.iter().all(|&p| p == 68));
}

#[test]
fn unified_kindle_reader_kit_view_comic_controls_and_drawer_on_ksc_and_kpw6() {
    use kindle_comic_kit::ComicFitMode;
    use kindle_eink_ui::FrameArena;
    use kindle_reader_kit::{
        ComicDirection, ComicLayoutMode, ControlProfile, PageScene, ReaderAction, ReaderDrawerTab,
        ReaderPanelTab,
    };
    use crate::eink_ui::backend_worker::BackendEvent;

    for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
        let tmp = TempDir::new().unwrap();
        let mut rt = make_runtime(profile, tmp.path());
        let first_comic = rt.app().core.comics[0].id.clone();

        let _ = rt.render_frame(RefreshIntent::Auto).unwrap();
        let _ = rt
            .dispatch(BiliAction::OpenReader {
                comic_id: first_comic.clone(),
                episode_index: Some(0),
            })
            .unwrap();

        // Active scene must be PageScene::FullBleedRaster with PhotoRaw preencoded image.
        assert!(matches!(
            rt.app().current_page_scene(),
            PageScene::FullBleedRaster(ref img) if img.class == SurfaceClass::PhotoRaw && img.preencoded_spec.is_some()
        ));

        // 4-tab comic reader configuration (TOC, Display, Comic + Download App Tab).
        assert!(!rt.app().unified_reader.panel.app_config.search);
        assert!(!rt.app().unified_reader.panel.app_config.script);
        assert_eq!(rt.app().unified_reader.panel.app_config.tabs.len(), 1);
        assert_eq!(rt.app().unified_reader.panel.app_config.tabs[0].id, "download");
        assert!(rt.app().unified_reader.panel.app_config.validate().is_ok());

        // Direct invocation of shared `kindle_reader_kit::render_reader_view` succeeds on KSC & KPW6.
        {
            let mut sub_arena = FrameArena::<ReaderAction>::new();
            let mut sub_ui = sub_arena.begin(rt.theme());
            let _root = rt.app().render_unified_reader_view(&mut sub_ui);
            assert!(sub_arena.node_count() > 0);
        }

        // Exercise left drawer (TOC + Bookmarks) and bottom panels (Display + ModeSettings + Download App tab).
        for action in [
            ReaderAction::ToggleChrome,
            ReaderAction::ScrubComicPage(3),
            ReaderAction::ReturnFromComicJump,
            ReaderAction::OpenDrawer(ReaderDrawerTab::Toc),
            ReaderAction::OpenDrawer(ReaderDrawerTab::Bookmarks),
            ReaderAction::SelectTab(ReaderPanelTab::Display),
            ReaderAction::SelectTab(ReaderPanelTab::ModeSettings),
            ReaderAction::SelectTab(ReaderPanelTab::App(0)),
            ReaderAction::AppAction("download".to_owned()),
            ReaderAction::AppAction("download_next_10".to_owned()),
        ] {
            let _ = rt.dispatch(BiliAction::Reader(action)).unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
        }

        // Exercise Comic ControlProfile mutations: layout, direction, fit, smart crop, split_wide, contrast, sharpen, BlueNoise.
        let _ = rt
            .dispatch(BiliAction::Reader(ReaderAction::SetComicLayout(
                ComicLayoutMode::VerticalStrip,
            )))
            .unwrap();
        assert_eq!(rt.app().reader_ctrl.mode(), ReadingMode::VerticalStrip);

        let _ = rt
            .dispatch(BiliAction::Reader(ReaderAction::SetComicLayout(
                ComicLayoutMode::Single,
            )))
            .unwrap();
        let _ = rt
            .dispatch(BiliAction::Reader(ReaderAction::SetComicDirection(
                ComicDirection::Ltr,
            )))
            .unwrap();
        let _ = rt
            .dispatch(BiliAction::Reader(ReaderAction::SetComicFit(
                ComicFitMode::FitWidth,
            )))
            .unwrap();
        assert_eq!(rt.app().core.prefs.fit, FitMode::Width);
        let _ = rt
            .dispatch(BiliAction::Reader(ReaderAction::ToggleSmartCrop))
            .unwrap();
        let _ = rt
            .dispatch(BiliAction::Reader(ReaderAction::ToggleComicSplitWide))
            .unwrap();
        let _ = rt
            .dispatch(BiliAction::Reader(ReaderAction::SetComicContrast(20)))
            .unwrap();
        let _ = rt
            .dispatch(BiliAction::Reader(ReaderAction::SetComicSharpenPercent(80)))
            .unwrap();
        let _ = rt
            .dispatch(BiliAction::Reader(ReaderAction::SetComicDither(
                kindle_imaging::SpatialDither::BlueNoise,
            )))
            .unwrap();
        assert_eq!(rt.app().core.prefs.dither, SpatialDither::BlueNoise);
        assert!(rt.app().core.prefs.smart_crop);
        assert!(rt.app().core.prefs.split_wide);
        assert_eq!(rt.app().core.prefs.contrast, 20);
        assert!((rt.app().core.prefs.sharpen - 0.8).abs() < 0.01);
        assert!(matches!(
            rt.app().unified_reader.panel.profile,
            ControlProfile::Comic(ref c)
                if c.dither == kindle_imaging::SpatialDither::BlueNoise
                    && c.smart_crop
                    && c.split_wide
                    && c.fit_mode == ComicFitMode::FitWidth
                    && c.contrast == 20
        ));

        // Exercise unified ImageLightbox + zoom reset.
        let _ = rt
            .dispatch(BiliAction::Reader(ReaderAction::OpenLightbox))
            .unwrap();
        assert!(rt.app().unified_reader.lightbox().is_some());
        let _ = rt
            .dispatch(BiliAction::Reader(ReaderAction::LightboxZoomStep(2)))
            .unwrap();
        assert!(rt.app().unified_reader.lightbox().unwrap().is_zoomed());
        let _ = rt
            .dispatch(BiliAction::Reader(ReaderAction::ResetComicZoom))
            .unwrap();
        assert!(!rt.app().unified_reader.lightbox().unwrap().is_zoomed());
        let _ = rt
            .dispatch(BiliAction::Reader(ReaderAction::CloseLightbox))
            .unwrap();
        assert!(rt.app().unified_reader.lightbox().is_none());

        // Exercise backend wallet / unlock quote / session refresh events.
        let sample_wallet = "Gold 500 | Coupon 2";
        let _ = rt
            .dispatch(BiliAction::Backend(BackendEvent::WalletLoaded {
                summary: sample_wallet.into(),
            }))
            .unwrap();
        assert_eq!(rt.app().core.wallet_summary.as_deref(), Some(sample_wallet));
        let _ = rt
            .dispatch(BiliAction::Backend(BackendEvent::UnlockQuoteReady {
                comic_id: first_comic,
                episode_id: "ep-1".into(),
                pay_gold: Some(49.0),
                wallet_summary: Some(sample_wallet.into()),
            }))
            .unwrap();
        assert!(rt.app().core.pending_unlock_quote.is_some());
        let _ = rt
            .dispatch(BiliAction::Backend(BackendEvent::SessionRefreshed {
                account_name: "KindleReader".into(),
            }))
            .unwrap();
        assert_eq!(rt.app().core.account_name, "KindleReader");

        rt.backend().assert_du_updates_strictly_binary();
    }
}

#[test]
fn kpw6_636x848_ergonomics_chrome_dirty_ratio_warmth_modal_and_qr_login() {
    use kindle_reader_kit::{ReaderAction, ReaderDrawerTab, ReaderPanelTab};

    let tmp = TempDir::new().unwrap();
    let mut rt = make_runtime(DeviceProfile::Paperwhite6, tmp.path());

    // 1. KPW6 geometry consistency: ThemeMetrics == SurfaceGeometry.logical_size() == ComicReaderController.
    let geom = rt.backend().geometry();
    assert_eq!((rt.theme().logical_width, rt.theme().logical_height), (636, 848));
    assert_eq!((rt.theme().physical_width, rt.theme().physical_height), (1272, 1696));
    assert_eq!(geom.logical_size(), (636, 848));
    assert_eq!(
        (
            rt.app().reader_ctrl.vertical.viewport_width,
            rt.app().reader_ctrl.vertical.viewport_height
        ),
        (636, 848)
    );

    // 2. Shelf cover tap opens comic detail by default; toggling `tap_cover_open_reader`
    //    in Settings switches tap to open reader directly and long-press to open detail.
    let _ = rt.render_frame(RefreshIntent::Auto).unwrap();
    assert!(
        rt.arena()
            .hit_boxes()
            .iter()
            .any(|hb| matches!(hb.action, BiliAction::OpenDetail(_))),
        "shelf cover tap must open comic detail by default"
    );
    assert!(
        rt.arena()
            .long_press_hit_boxes
            .iter()
            .any(|hb| matches!(hb.action, BiliAction::OpenReader { .. })),
        "shelf cover long-press must open reader directly by default"
    );
    let _ = rt.dispatch(BiliAction::ToggleTapCoverOpenReader).unwrap();
    assert!(
        rt.arena()
            .hit_boxes()
            .iter()
            .any(|hb| matches!(hb.action, BiliAction::OpenReader { .. })),
        "shelf cover tap must open reader directly when setting is enabled"
    );
    assert!(
        rt.arena()
            .long_press_hit_boxes
            .iter()
            .any(|hb| matches!(hb.action, BiliAction::OpenDetail(_))),
        "shelf cover long-press must open comic detail when setting is enabled"
    );
    let _ = rt.dispatch(BiliAction::ToggleTapCoverOpenReader).unwrap();

    let _ = rt.dispatch(BiliAction::ToggleSortPopover).unwrap();
    rt.backend().assert_min_touch_targets(rt.arena());
    assert!(
        rt.arena()
            .hit_boxes()
            .iter()
            .any(|hb| hb.action == BiliAction::SetShelfSort(ShelfSort::Title)),
        "shelf menu sort items must be reachable"
    );
    // Tap in the lower shelf area outside the popover must dismiss popover (not open a comic).
    let _ = rt.tap(318, 720).unwrap();
    assert_eq!(rt.app().screen, Screen::Shelf);
    assert!(!rt.app().sort_popover_open);

    // 3. Dedicated QR Login screen renders white-backed QR and action buttons cleanly on 636px KPW6.
    let _ = rt.dispatch(BiliAction::Navigate(Screen::QrLogin)).unwrap();
    rt.backend().assert_min_touch_targets(rt.arena());
    let qr_btn = rt
        .arena()
        .hit_boxes()
        .iter()
        .find(|hb| hb.action == BiliAction::RefreshQr)
        .expect("RefreshQr button hit box")
        .touch_rect;
    let sleep_btn = rt
        .arena()
        .hit_boxes()
        .iter()
        .find(|hb| hb.action == BiliAction::EnterSleepCover)
        .expect("EnterSleepCover button hit box")
        .touch_rect;
    assert!(qr_btn.x + qr_btn.w <= 636 && sleep_btn.x + sleep_btn.w <= 636);

    // 4. Reader chrome toggle dirty ratio stays bounded on KPW6 (status bar + top bar + comic strip + bottom bar).
    let first_comic = rt.app().core.comics[0].id.clone();
    let _ = rt
        .dispatch(BiliAction::OpenReader {
            comic_id: first_comic,
            episode_index: Some(0),
        })
        .unwrap();
    let (phys_w, phys_h) = geom.canvas_size();
    let open_plan = rt.dispatch(BiliAction::ReaderToggleChrome).unwrap();
    let open_dirty = open_plan.dirty_ratio(phys_w, phys_h);
    assert!(
        open_dirty < 0.30,
        "KPW6 chrome+strip open dirty ratio must be < 0.30, got {open_dirty:.4}"
    );
    rt.backend().assert_min_touch_targets(rt.arena());

    // 5. Display tab (via render_reader_view_mapped) exposes Warmth slider on KPW6.
    let _ = rt
        .dispatch(BiliAction::Reader(ReaderAction::SelectTab(
            ReaderPanelTab::Display,
        )))
        .unwrap();
    rt.backend().assert_min_touch_targets(rt.arena());
    let warmth_hb = rt
        .arena()
        .hit_boxes()
        .iter()
        .find(|hb| matches!(hb.action, BiliAction::Reader(ReaderAction::SetFrontlightWarmth(_))))
        .expect("Warmth slider hit boxes must be available on KPW6")
        .clone();
    let BiliAction::Reader(ReaderAction::SetFrontlightWarmth(target_warmth)) = warmth_hb.action
    else {
        unreachable!();
    };
    let _ = rt.dispatch(warmth_hb.action).unwrap();
    assert_eq!(rt.app().core.prefs.warmth, target_warmth);
    assert_eq!(
        rt.app().unified_reader.panel.display.frontlight_warmth,
        target_warmth
    );

    // 6. TOC drawer & Lightbox rendered via render_reader_view_mapped satisfy KPW6 targets & DU audit.
    let _ = rt
        .dispatch(BiliAction::Reader(ReaderAction::OpenDrawer(
            ReaderDrawerTab::Toc,
        )))
        .unwrap();
    rt.backend().assert_min_touch_targets(rt.arena());
    let _ = rt
        .dispatch(BiliAction::Reader(ReaderAction::OpenLightbox))
        .unwrap();
    rt.backend().assert_min_touch_targets(rt.arena());
    let _ = rt
        .dispatch(BiliAction::Reader(ReaderAction::CloseLightbox))
        .unwrap();

    rt.backend().assert_du_updates_strictly_binary();
}

#[test]
fn wide_spread_page_uses_real_index_dimensions_and_is_not_paired() {
    use kindle_comic_kit::{ReadingMode, SpreadPair};

    use crate::domain::{Comic, ComicDetail, Episode, EpisodeAccess, ImageIndex, PageDescriptor};
    use crate::eink_ui::backend_worker::BackendEvent;

    let tmp = TempDir::new().unwrap();
    let backend = HeadlessBackend::new_ksc();
    let geom = backend.geometry();
    let config = AppConfig {
        data_dir: tmp.path().to_path_buf(),
        device: DeviceProfile::Scribe,
        demo: false,
        offline: true,
        initial_screen: Screen::Shelf,
    };
    let mut app = BiliEinkApp::new(config, geom);
    app.core.prefs.reading_mode = ReadingMode::DoubleSpread;

    let comic = Comic {
        id: "comic-spread".into(),
        title: "Spread Test Manga".into(),
        ..Comic::default()
    };
    let episode = Episode {
        id: "ep-spread".into(),
        comic_id: comic.id.clone(),
        title: "Chapter 1".into(),
        short_title: "1".into(),
        order: 1.0,
        access: EpisodeAccess::Free,
        ..Episode::default()
    };
    app.core.comics.push(comic.clone());
    app.core.details.insert(
        comic.id.clone(),
        ComicDetail {
            comic: comic.clone(),
            episodes: vec![episode.clone()],
            extra: serde_json::Value::Null,
        },
    );

    let index = ImageIndex {
        episode_id: episode.id.clone(),
        revision: "rev-spread-1".into(),
        images: vec![
            PageDescriptor { id: "p0".into(), index: 0, width: 1200, height: 1800 },
            PageDescriptor { id: "p1".into(), index: 1, width: 1200, height: 1800 },
            PageDescriptor { id: "p2".into(), index: 2, width: 1200, height: 1800 },
            PageDescriptor { id: "p3".into(), index: 3, width: 2400, height: 1600 },
            PageDescriptor { id: "p4".into(), index: 4, width: 1200, height: 1800 },
            PageDescriptor { id: "p5".into(), index: 5, width: 1200, height: 1800 },
        ],
        paths: Vec::new(),
        extra: serde_json::Value::Null,
    };
    app.core
        .store
        .as_ref()
        .unwrap()
        .save_index(&app.core.account_id, &index)
        .unwrap();

    app.open_reader_session(&comic.id, Some(0));
    assert_eq!(
        app.reader_ctrl.spreads(),
        &[
            SpreadPair::Single(0),
            SpreadPair::Pair { left: 2, right: 1, primary: 1 },
            SpreadPair::Single(3),
            SpreadPair::Pair { left: 5, right: 4, primary: 4 },
        ],
        "2400x1600 wide spread at page 3 must stay Single, while portrait pages pair normally"
    );

    // Online EpisodeIndexReady must also propagate real page dimensions dynamically,
    // falling back to canvas size only for pages whose dimensions are (0, 0).
    let theme = ThemeMetrics::for_profile(HwProfile::Scribe, false);
    let mut rt = EinkRuntime::new(app, backend, theme);
    let _ = rt
        .dispatch(BiliAction::Backend(BackendEvent::EpisodeIndexReady {
            comic_id: comic.id.clone(),
            episode_id: episode.id.clone(),
            total_pages: 4,
            page_dims: vec![(1200, 1800), (2400, 1600), (1200, 1800), (0, 0)],
        }))
        .unwrap();
    assert_eq!(
        rt.app().reader_ctrl.spreads(),
        &[
            SpreadPair::Single(0),
            SpreadPair::Single(1),
            SpreadPair::Pair { left: 3, right: 2, primary: 2 },
        ],
        "EpisodeIndexReady must keep 2400x1600 Single while falling back unknown (0, 0) to canvas size"
    );
}

#[test]
fn scribe3_nofrontlight_disables_frontlight_capabilities() {
    let tmp = TempDir::new().unwrap();
    let backend = HeadlessBackend::new_for_profile(
        HwProfile::Scribe3NoFrontlight,
        kindle_eink_ui::Rotation::Deg0,
        false,
    );
    let config = AppConfig {
        data_dir: tmp.path().to_path_buf(),
        device: DeviceProfile::from_hw(HwProfile::Scribe3NoFrontlight),
        demo: false,
        offline: true,
        initial_screen: Screen::Shelf,
    };
    let app = BiliEinkApp::new(config, backend.geometry());
    assert_eq!(app.core.config.hw_profile(), HwProfile::Scribe3NoFrontlight);
    assert!(!app.core.frontlight.capabilities().brightness);
    assert!(!app.core.frontlight.capabilities().warmth);
}

#[test]
fn decode_bytes_enforces_limits_on_fallback_path() {
    use crate::eink_ui::imaging::decode_bytes_to_gray8;

    // Minimal GIF89a header declaring 20000 x 20000 (exceeds MAX_IMAGE_WIDTH = 16384
    // and MAX_DECODED_BYTES = 64 MiB). Goes through the `image::ImageReader` fallback.
    let mut gif_bomb = Vec::new();
    gif_bomb.extend_from_slice(b"GIF89a");
    gif_bomb.extend_from_slice(&20_000u16.to_le_bytes()); // logical screen width
    gif_bomb.extend_from_slice(&20_000u16.to_le_bytes()); // logical screen height
    gif_bomb.push(0x80); // global color table flag (2 entries)
    gif_bomb.push(0x00); // background color index
    gif_bomb.push(0x00); // pixel aspect ratio
    gif_bomb.extend_from_slice(&[0, 0, 0, 255, 255, 255]); // 2-entry RGB palette
    gif_bomb.push(0x2C); // image descriptor
    gif_bomb.extend_from_slice(&0u16.to_le_bytes()); // left
    gif_bomb.extend_from_slice(&0u16.to_le_bytes()); // top
    gif_bomb.extend_from_slice(&20_000u16.to_le_bytes()); // width
    gif_bomb.extend_from_slice(&20_000u16.to_le_bytes()); // height
    gif_bomb.push(0x00); // flags
    gif_bomb.push(0x02); // LZW min code size
    gif_bomb.push(0x00); // block terminator
    gif_bomb.push(0x3B); // GIF trailer

    assert!(
        decode_bytes_to_gray8(&gif_bomb).is_err(),
        "oversized fallback GIF must be rejected by image::Limits instead of allocating"
    );
}

#[test]
fn interactive_cold_page_turn_is_non_blocking_renders_loading_and_polls_to_ready() {
    use std::time::Instant;
    use crate::eink_ui::backend_worker::BackendEvent;
    use crate::eink_ui::imaging::{INTERACTIVE_PAGE_WAIT, MangaImagePipeline, PageAcquireOutcome};
    use kindle_reader_kit::PageScene;

    let tmp = TempDir::new().unwrap();
    let geom = HeadlessBackend::new_kpw6().geometry();
    let mut pipe = MangaImagePipeline::new(
        tmp.path().join("thumbs"),
        geom,
        FitMode::Page,
        SpatialDither::Bayer8,
        false,
        false,
    );

    // 1. Online page with `None` source must return `Pending` immediately without blocking.
    pipe.set_episode_with_mode("ep-async", vec![None, None], 2, 0, false);
    let t0 = Instant::now();
    let outcome = pipe.try_acquire_page(0, 2, INTERACTIVE_PAGE_WAIT);
    assert!(
        matches!(outcome, PageAcquireOutcome::Pending),
        "missing online page must immediately return Pending"
    );
    assert!(
        t0.elapsed() < Duration::from_millis(200),
        "non-blocking try_acquire_page must never stall for seconds"
    );

    // 2. Registering a real PNG page transitions cleanly to Ready/WarmHit.
    let p0 = tmp.path().join("p0.png");
    image::GrayImage::from_pixel(120, 180, image::Luma([96]))
        .save(&p0)
        .unwrap();
    pipe.register_online_page("ep-async", 0, p0.clone(), 0, 2);
    let (_, prep, _) = pipe.acquire_page(0, 2);
    assert!(prep.is_some());
    assert!(matches!(
        pipe.try_acquire_page(0, 2, Duration::ZERO),
        PageAcquireOutcome::WarmHit(_)
    ));

    // 3. Full BiliEinkApp interactive async loading flow:
    //    pending page renders clean loading card (no fake synthetic page),
    //    and recovers seamlessly on OnlinePageReady + PollPendingPage.
    let mut rt = make_runtime(DeviceProfile::Paperwhite6, tmp.path());
    rt.app_mut().set_async_page_loading(true);
    let comic_id = rt.app().core.comics[0].id.clone();
    let _ = rt
        .dispatch(BiliAction::OpenReader {
            comic_id,
            episode_index: Some(0),
        })
        .unwrap();

    // Simulate an online episode where page 0 has not arrived on disk yet.
    let ep_id = rt.app().reader.as_ref().unwrap().episode_id.clone();
    let total = rt.app().reader.as_ref().unwrap().total_pages.max(2);
    rt.app_mut().pipeline.set_episode_with_mode(
        &ep_id,
        vec![None; total],
        total,
        0,
        false,
    );
    if let Some(session) = rt.app_mut().reader.as_mut() {
        session.page_paths = vec![None; total];
    }

    let t_turn = Instant::now();
    let _ = rt.dispatch(BiliAction::ReaderNextPage).unwrap();
    assert!(
        t_turn.elapsed() < Duration::from_millis(250),
        "interactive cold page turn must not block the UI thread"
    );
    assert!(
        rt.app().pending_reader_page.is_some(),
        "missing page in interactive mode must enter pending loading state"
    );
    assert!(
        rt.app().current_prepared.is_none(),
        "pending page must not install a fake prepared page"
    );
    // Rendering the pending loading card (both chrome-hidden and chrome-open) must succeed cleanly.
    let _ = rt.render_frame(RefreshIntent::FastUi).unwrap();
    let _ = rt.dispatch(BiliAction::ReaderToggleChrome).unwrap();
    assert!(rt.app().pending_reader_page.is_some());
    let _ = rt.dispatch(BiliAction::ReaderToggleChrome).unwrap();

    // Deliver the real downloaded page via OnlinePageReady and pump PollPendingPage if still decoding.
    let target_page = rt.app().reader.as_ref().unwrap().page_index;
    let _ = rt
        .dispatch(BiliAction::Backend(BackendEvent::OnlinePageReady {
            episode_id: ep_id,
            page_index: target_page,
            path: p0,
            total_pages: total,
        }))
        .unwrap();
    for _ in 0..200 {
        if rt.app().pending_reader_page.is_none() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
        let _ = rt.dispatch(BiliAction::PollPendingPage).unwrap();
    }
    assert!(
        rt.app().pending_reader_page.is_none(),
        "PollPendingPage / OnlinePageReady must clear pending state once decoded"
    );
    assert!(matches!(
        rt.app().current_page_scene(),
        PageScene::FullBleedRaster(ref img) if img.class == SurfaceClass::PhotoRaw && img.preencoded_spec.is_some()
    ));

    // Navigating away from the reader clears any pending state cleanly.
    let _ = rt.dispatch(BiliAction::Navigate(Screen::Shelf)).unwrap();
    assert!(rt.app().pending_reader_page.is_none());
}

#[test]
fn round1_walkthrough_regressions_nav_tap_zone_rotate_and_clear_cache() {
    use kindle_hw::gestures::TapZonePreset;
    use kindle_reader_kit::ReaderAction;

    let tmp = TempDir::new().unwrap();
    let mut rt = make_runtime(DeviceProfile::Scribe, tmp.path());
    let first_comic = rt.app().core.comics[0].id.clone();

    // 1. Back navigation across Explore/Rank/Search -> Detail -> Reader and Shelf/Settings -> subpages.
    for root in [Screen::Explore, Screen::Rank] {
        let _ = rt.dispatch(BiliAction::Navigate(root)).unwrap();
        let _ = rt.dispatch(BiliAction::OpenDetail(first_comic.clone())).unwrap();
        assert_eq!(rt.app().screen, Screen::Detail);
        let _ = rt.dispatch(BiliAction::NavigateBack).unwrap();
        assert_eq!(rt.app().screen, root);
    }

    let _ = rt.dispatch(BiliAction::Navigate(Screen::Explore)).unwrap();
    let _ = rt.dispatch(BiliAction::Navigate(Screen::Search)).unwrap();
    let _ = rt.dispatch(BiliAction::OpenDetail(first_comic.clone())).unwrap();
    let _ = rt
        .dispatch(BiliAction::OpenReader {
            comic_id: first_comic.clone(),
            episode_index: Some(0),
        })
        .unwrap();
    assert_eq!(rt.app().screen, Screen::Reader);
    let _ = rt.dispatch(BiliAction::Reader(ReaderAction::Back)).unwrap();
    assert_eq!(rt.app().screen, Screen::Detail);
    let _ = rt.dispatch(BiliAction::NavigateBack).unwrap();
    assert_eq!(rt.app().screen, Screen::Search);
    let _ = rt.dispatch(BiliAction::NavigateBack).unwrap();
    assert_eq!(rt.app().screen, Screen::Explore);

    // Shelf -> Reader -> Back returns to Shelf.
    let _ = rt.dispatch(BiliAction::Navigate(Screen::Shelf)).unwrap();
    let _ = rt
        .dispatch(BiliAction::OpenReader {
            comic_id: first_comic.clone(),
            episode_index: Some(0),
        })
        .unwrap();
    let _ = rt.dispatch(BiliAction::Reader(ReaderAction::Back)).unwrap();
    assert_eq!(rt.app().screen, Screen::Shelf);

    // Shelf -> Downloads/QrLogin -> Back returns to Shelf; Settings -> Downloads/QrLogin -> Back returns to Settings.
    for (origin, sub) in [
        (Screen::Shelf, Screen::Downloads),
        (Screen::Shelf, Screen::QrLogin),
        (Screen::Settings, Screen::Downloads),
        (Screen::Settings, Screen::QrLogin),
    ] {
        let _ = rt.dispatch(BiliAction::Navigate(origin)).unwrap();
        let _ = rt.dispatch(BiliAction::Navigate(sub)).unwrap();
        assert_eq!(rt.app().screen, sub);
        let _ = rt.dispatch(BiliAction::NavigateBack).unwrap();
        assert_eq!(rt.app().screen, origin);
    }

    // 2. Portrait 180 flip persists across sync and reader actions.
    let _ = rt
        .dispatch(BiliAction::OpenReader {
            comic_id: first_comic.clone(),
            episode_index: Some(0),
        })
        .unwrap();
    assert!(!rt.app().core.prefs.portrait_rotated_180);
    assert!(!rt.app().unified_reader.panel.display.is_rotated_180());
    let _ = rt
        .dispatch(BiliAction::Reader(ReaderAction::ToggleRotate180))
        .unwrap();
    assert!(rt.app().core.prefs.portrait_rotated_180);
    assert!(rt.app().unified_reader.panel.display.is_rotated_180());
    let _ = rt.dispatch(BiliAction::TogglePortrait180).unwrap();
    assert!(!rt.app().core.prefs.portrait_rotated_180);
    assert!(!rt.app().unified_reader.panel.display.is_rotated_180());

    // 3. TapZonePreset propagates to ComicReaderController (`SwipeOnly` suppresses side-edge tap page turns).
    let _ = rt
        .dispatch(BiliAction::SelectTapZonePreset(TapZonePreset::SwipeOnly))
        .unwrap();
    let page_before = rt.app().reader.as_ref().unwrap().page_index;
    let action = rt
        .app_mut()
        .reader_ctrl
        .handle_gesture(kindle_eink_ui::Gesture::Tap { x: 40, y: 600 }, 930.0, 1240.0);
    assert_eq!(action, kindle_comic_kit::ComicAction::None);
    assert_eq!(rt.app().reader.as_ref().unwrap().page_index, page_before);

    // 4. ConfirmClearCache clears on-disk transient caches and resets usage to 0.
    let online_file = tmp.path().join("online-pages").join("ep1").join("0.jpg");
    std::fs::create_dir_all(online_file.parent().unwrap()).unwrap();
    std::fs::write(&online_file, vec![0xABu8; 2048]).unwrap();
    assert!(rt.app().core.compute_cache_usage_bytes() >= 2048);
    let _ = rt.dispatch(BiliAction::ConfirmClearCache).unwrap();
    assert!(!online_file.exists());
    assert_eq!(rt.app().core.storage_usage_bytes, 0);
}

#[test]
fn detail_loaded_replaces_synthetic_reader_placeholder_episode() {
    use crate::domain::{Comic, ComicDetail, Episode, EpisodeAccess};
    use crate::eink_ui::backend_worker::BackendEvent;

    let tmp = TempDir::new().unwrap();
    let backend = HeadlessBackend::new_ksc();
    let geom = backend.geometry();
    let config = AppConfig {
        data_dir: tmp.path().to_path_buf(),
        device: DeviceProfile::Scribe,
        demo: false,
        offline: true,
        initial_screen: Screen::Shelf,
    };
    let mut app = BiliEinkApp::new(config, geom);
    let comic_id = "mc99999".to_owned();
    app.core.comics.push(Comic {
        id: comic_id.clone(),
        title: "Unsynced Direct Open Comic".into(),
        ..Default::default()
    });
    assert!(!app.core.has_persisted_detail(&comic_id));

    let theme = ThemeMetrics::for_profile(kindle_hw::DeviceProfile::Scribe, false);
    let mut rt = EinkRuntime::new(app, backend, theme);
    let _ = rt
        .dispatch(BiliAction::OpenReader {
            comic_id: comic_id.clone(),
            episode_index: None,
        })
        .unwrap();
    assert_eq!(rt.app().screen, Screen::Reader);
    assert_eq!(
        rt.app().reader.as_ref().unwrap().episode_id,
        format!("{comic_id}-ep1")
    );

    let real_detail = ComicDetail {
        comic: Comic {
            id: comic_id.clone(),
            title: "Unsynced Direct Open Comic".into(),
            ..Default::default()
        },
        episodes: vec![Episode {
            id: "real-ep-88123".into(),
            comic_id: comic_id.clone(),
            title: "Chapter 1".into(),
            short_title: "1".into(),
            order: 1.0,
            access: EpisodeAccess::Free,
            expires_at: None,
            pay_gold: None,
            read: false,
            extra: serde_json::Value::Null,
        }],
        extra: serde_json::Value::Null,
    };
    let _ = rt
        .dispatch(BiliAction::Backend(BackendEvent::DetailLoaded {
            detail: real_detail,
        }))
        .unwrap();
    assert!(rt.app().core.has_persisted_detail(&comic_id));
    assert_eq!(
        rt.app().reader.as_ref().unwrap().episode_id,
        "real-ep-88123"
    );
}


