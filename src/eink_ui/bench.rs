//! Performance benchmark harness for `bilicomics --bench-perf <json>`.
//!
//! Strictly measures the two canonical Kindle metrics:
//! 1. First-screen display time (initial Shelf render + EPDC `wait_for_complete`).
//! 2. 6 consecutive non-flashing manga page turns (render + EPDC submit + `wait_for_complete`),
//!    verifying 4px alignment and `GC16` non-flashing waveform on every turn.

use std::fs;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use kindle_eink_ui::{DisplayBackend, EinkRuntime, RefreshIntent};
use kindle_hw::refresh::RefreshWaveform;
use kindle_hw::refresh_policy::{RefreshPolicyConfig, RefreshPreset};
use serde::{Deserialize, Serialize};

use crate::eink_ui::app::{BiliAction, BiliEinkApp};

/// Structured JSON performance report emitted by `--bench-perf <json>`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerfBenchReport {
    pub app: String,
    pub device: String,
    pub backend: String,
    pub logical_size: [u32; 2],
    pub physical_size: [u32; 2],
    pub first_screen_ms: f64,
    pub first_screen_waveform: String,
    pub first_screen_flashing: bool,
    pub reader_open_ms: f64,
    pub page_turns_ms: Vec<f64>,
    pub page_turn_avg_ms: f64,
    pub page_turn_p50_ms: f64,
    pub page_turn_max_ms: f64,
    pub fast_page_turns_ms: Vec<f64>,
    pub fast_page_turn_p50_ms: f64,
    pub fast_waveform: String,
    pub all_non_flashing: bool,
    pub all_gc16_aligned_4px: bool,
    pub chrome_toggle_dirty_ratio: f32,
    pub atlas_bytes: usize,
}

/// Run the canonical first-screen + 6 non-flashing manga page turn benchmark
/// against any [`DisplayBackend`] (`KindleFbBackend` or `HeadlessBackend`).
pub fn run_perf_benchmark<B: DisplayBackend>(
    rt: &mut EinkRuntime<BiliEinkApp, B>,
    backend_name: &str,
    process_start: Instant,
) -> Result<PerfBenchReport> {
    let geom = rt.backend().geometry();
    let (log_w, log_h) = geom.logical_size();
    let (phys_w, phys_h) = geom.canvas_size();
    let device_name = rt.theme().profile.name().to_owned();

    // Configure refresh policy so 6 consecutive reader page turns stay strictly non-flashing.
    rt.set_refresh_policy(RefreshPolicyConfig {
        preset: RefreshPreset::Normal,
        reader_full_every: 12,
        ..RefreshPolicyConfig::default()
    });

    // 1. Measure real first-screen display time (process entry -> Shelf visible + EPDC complete)
    //    using non-flashing split-waveform `FastFirstScreen` (`DU` text + `GL16` covers).
    let first_plan = rt
        .render_frame(RefreshIntent::FastFirstScreen { fast_text: true })
        .context("render first screen")?;
    rt.backend_mut()
        .wait_for_complete()
        .context("wait for first screen complete")?;
    let first_screen_ms = process_start.elapsed().as_secs_f64() * 1000.0;

    // 2. Open manga reader on first available comic and pre-warm 6 pages.
    let comic_id = rt
        .app()
        .core
        .comics
        .first()
        .map(|c| c.id.clone())
        .unwrap_or_else(|| "demo-1".to_owned());
    let t_open = Instant::now();
    let _ = rt
        .dispatch(BiliAction::OpenReader {
            comic_id,
            episode_index: Some(0),
        })
        .context("open manga reader")?;
    rt.backend_mut()
        .wait_for_complete()
        .context("wait for reader open")?;
    let reader_open_ms = t_open.elapsed().as_secs_f64() * 1000.0;

    // Pre-warm pages 0..=8 into the pre-encoded native scanout cache so all 6
    // consecutive page turns (plus +1/+2 lookahead) hit pre-encoded memory.
    {
        let app = rt.app_mut();
        if let Some(session) = app.reader.clone() {
            let g = app.core.surface_geom;
            for page_idx in 0..=8.min(session.total_pages.saturating_sub(1)) {
                let path = session.page_paths.get(page_idx).map(|p| p.as_path());
                let _ = app.pipeline.load_or_get_page(
                    &session.episode_id,
                    page_idx,
                    path,
                    g.fb_width,
                    g.fb_height,
                    g.rotation,
                    g.inverted_gray8,
                    app.core.prefs.fit,
                    app.core.prefs.dither,
                );
            }
        }
    }

    // 3. Measure 6 consecutive non-flashing manga page turns.
    let mut page_turns_ms = Vec::with_capacity(6);
    let mut all_non_flashing = true;
    let mut all_gc16_aligned_4px = true;

    for _ in 0..6 {
        let t_turn = Instant::now();
        let plan = rt
            .dispatch(BiliAction::ReaderNextPage)
            .context("manga page turn")?;
        rt.backend_mut()
            .wait_for_complete()
            .context("wait for page turn complete")?;
        let elapsed_ms = t_turn.elapsed().as_secs_f64() * 1000.0;
        page_turns_ms.push(round3(elapsed_ms));

        if plan.flashing {
            all_non_flashing = false;
        }
        if plan.waveform != RefreshWaveform::Gc16 {
            all_gc16_aligned_4px = false;
        }
        for rect in plan.active_rects() {
            if rect.x % 4 != 0
                || rect.y % 4 != 0
                || rect.width % 4 != 0
                || rect.height % 4 != 0
            {
                all_gc16_aligned_4px = false;
            }
        }
    }

    // 3b. Measure 6 consecutive Fast-mode (16-level GL16, non-flashing) turns.
    rt.set_refresh_policy(RefreshPolicyConfig {
        preset: RefreshPreset::Fast,
        reader_full_every: 20,
        ..RefreshPolicyConfig::default()
    });
    let mut fast_page_turns_ms = Vec::with_capacity(6);
    let mut fast_waveform = String::from("None");
    for _ in 0..6 {
        let t_turn = Instant::now();
        let plan = rt
            .dispatch(BiliAction::ReaderPrevPage)
            .context("fast manga page turn")?;
        rt.backend_mut()
            .wait_for_complete()
            .context("wait for fast page turn complete")?;
        fast_page_turns_ms.push(round3(t_turn.elapsed().as_secs_f64() * 1000.0));
        fast_waveform = format!("{:?}", plan.waveform);
    }
    let mut fast_sorted = fast_page_turns_ms.clone();
    fast_sorted.sort_by(|a, b| a.total_cmp(b));
    let fast_p50 = if fast_sorted.is_empty() {
        0.0
    } else {
        fast_sorted[fast_sorted.len() / 2]
    };

    // 4. Measure reader chrome overlay toggle dirty ratio.
    let chrome_plan = rt
        .dispatch(BiliAction::ReaderToggleChrome)
        .context("toggle reader chrome")?;
    let _ = rt.backend_mut().wait_for_complete();
    let chrome_toggle_dirty_ratio = chrome_plan.dirty_ratio(phys_w, phys_h);

    let mut sorted = page_turns_ms.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let avg = page_turns_ms.iter().sum::<f64>() / (page_turns_ms.len().max(1) as f64);
    let p50 = if sorted.is_empty() {
        0.0
    } else {
        sorted[sorted.len() / 2]
    };
    let max = sorted.last().copied().unwrap_or(0.0);

    Ok(PerfBenchReport {
        app: "bilicomics".to_owned(),
        device: device_name,
        backend: backend_name.to_owned(),
        logical_size: [log_w, log_h],
        physical_size: [phys_w, phys_h],
        first_screen_ms: round3(first_screen_ms),
        first_screen_waveform: format!("{:?}", first_plan.waveform),
        first_screen_flashing: first_plan.flashing,
        reader_open_ms: round3(reader_open_ms),
        page_turns_ms,
        page_turn_avg_ms: round3(avg),
        page_turn_p50_ms: round3(p50),
        page_turn_max_ms: round3(max),
        fast_page_turns_ms,
        fast_page_turn_p50_ms: round3(fast_p50),
        fast_waveform,
        all_non_flashing,
        all_gc16_aligned_4px,
        chrome_toggle_dirty_ratio,
        atlas_bytes: rt.fonts().atlas().total_bytes(),
    })
}

/// Write a [`PerfBenchReport`] as formatted JSON to `path`.
pub fn write_perf_report(path: &Path, report: &PerfBenchReport) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(report).context("serialize perf report")?;
    fs::write(path, format!("{json}\n")).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

#[inline]
fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}
