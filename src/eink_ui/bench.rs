//! Honest continuous-turn performance benchmark harness for `bilicomics --bench-perf <json>`.
//!
//! Strictly measures the two canonical Kindle metrics without pre-bench page prewarming:
//! 1. First-screen display time (initial Shelf render + EPDC `wait_for_complete`).
//! 2. Honest continuous manga page turns via `kindle_bench::measure_continuous_turns`
//!    (clearing page caches before turn 0, recording true P50 / P95 / max latency,
//!    warm-hit vs cold-miss counts, 4px alignment, and non-flashing waveform).

use std::fs;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use kindle_bench::{
    ContinuousTurnOutcome, TurnCacheStatus, measure_continuous_turns, percentile_ms,
};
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
    pub prewarmed_before_bench: bool,
    pub logical_size: [u32; 2],
    pub physical_size: [u32; 2],
    pub first_screen_ms: f64,
    pub first_screen_waveform: String,
    pub first_screen_flashing: bool,
    pub reader_open_ms: f64,
    pub page_turns_ms: Vec<f64>,
    pub page_turn_avg_ms: f64,
    pub page_turn_p50_ms: f64,
    pub page_turn_p95_ms: f64,
    pub page_turn_max_ms: f64,
    pub warm_hit_count: usize,
    pub cold_miss_count: usize,
    pub fast_page_turns_ms: Vec<f64>,
    pub fast_page_turn_p50_ms: f64,
    pub fast_page_turn_p95_ms: f64,
    pub fast_waveform: String,
    pub all_non_flashing: bool,
    pub all_gc16_aligned_4px: bool,
    pub chrome_toggle_dirty_ratio: f32,
    pub atlas_bytes: usize,
}

/// Run the canonical first-screen + honest un-prewarmed continuous manga page-turn
/// benchmark against any [`DisplayBackend`] (`KindleFbBackend` or `HeadlessBackend`).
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

    // 1. Measure real first-screen display time (process entry -> Shelf visible + EPDC complete).
    let first_plan = rt
        .render_frame(RefreshIntent::FastFirstScreen { fast_text: true })
        .context("render first screen")?;
    rt.backend_mut()
        .wait_for_complete()
        .context("wait for first screen complete")?;
    let first_screen_ms = process_start.elapsed().as_secs_f64() * 1000.0;

    // 2. Open manga reader on first available comic (NO manual pre-bench page prewarming!).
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

    // 3. Honest continuous turns via `kindle_bench::measure_continuous_turns`:
    //    resets the page cache right before turn 0 so steady-state background
    //    `ComicPrefetchPipeline` behavior is measured honestly without cheating.
    let mut all_non_flashing = true;
    let mut all_gc16_aligned_4px = true;
    let mut turn_err: Option<anyhow::Error> = None;

    let normal_report = measure_continuous_turns(
        "bilicomics-normal-gc16",
        6,
        rt,
        |runtime| {
            runtime.app_mut().pipeline.clear_pages();
        },
        |runtime, _turn_idx| {
            let plan = match runtime
                .dispatch(BiliAction::ReaderNextPage)
                .context("manga page turn")
            {
                Ok(p) => p,
                Err(e) => {
                    turn_err = Some(e);
                    return ContinuousTurnOutcome::cold();
                }
            };
            if let Err(e) = runtime
                .backend_mut()
                .wait_for_complete()
                .context("wait for page turn complete")
            {
                turn_err = Some(e);
                return ContinuousTurnOutcome::cold();
            }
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
            let cache_status = if runtime.app().last_turn_was_warm {
                TurnCacheStatus::WarmHit
            } else {
                TurnCacheStatus::ColdMiss
            };
            ContinuousTurnOutcome {
                cache_status,
                is_full_refresh: plan.flashing,
            }
        },
    );
    if let Some(err) = turn_err {
        return Err(err);
    }

    let page_turns_ms: Vec<f64> = normal_report
        .samples
        .iter()
        .map(|s| round3(s.complete_ms))
        .collect();

    // 3b. Honest continuous turns in Fast mode (non-flashing GL16).
    rt.set_refresh_policy(RefreshPolicyConfig {
        preset: RefreshPreset::Fast,
        reader_full_every: 20,
        ..RefreshPolicyConfig::default()
    });
    let mut fast_waveform = String::from("None");
    let mut fast_err: Option<anyhow::Error> = None;
    let fast_report = measure_continuous_turns(
        "bilicomics-fast-gl16",
        6,
        rt,
        |runtime| {
            runtime.app_mut().pipeline.clear_pages();
        },
        |runtime, _turn_idx| {
            let plan = match runtime
                .dispatch(BiliAction::ReaderPrevPage)
                .context("fast manga page turn")
            {
                Ok(p) => p,
                Err(e) => {
                    fast_err = Some(e);
                    return ContinuousTurnOutcome::cold();
                }
            };
            if let Err(e) = runtime
                .backend_mut()
                .wait_for_complete()
                .context("wait for fast page turn complete")
            {
                fast_err = Some(e);
                return ContinuousTurnOutcome::cold();
            }
            fast_waveform = format!("{:?}", plan.waveform);
            let cache_status = if runtime.app().last_turn_was_warm {
                TurnCacheStatus::WarmHit
            } else {
                TurnCacheStatus::ColdMiss
            };
            ContinuousTurnOutcome {
                cache_status,
                is_full_refresh: plan.flashing,
            }
        },
    );
    if let Some(err) = fast_err {
        return Err(err);
    }
    let fast_page_turns_ms: Vec<f64> = fast_report
        .samples
        .iter()
        .map(|s| round3(s.complete_ms))
        .collect();

    // 4. Measure reader chrome overlay toggle dirty ratio.
    let chrome_plan = rt
        .dispatch(BiliAction::ReaderToggleChrome)
        .context("toggle reader chrome")?;
    let _ = rt.backend_mut().wait_for_complete();
    let chrome_toggle_dirty_ratio = chrome_plan.dirty_ratio(phys_w, phys_h);

    let avg = normal_report.mean_ms.unwrap_or(0.0);
    let p50 = normal_report
        .p50_ms
        .or_else(|| percentile_ms(&page_turns_ms, 50.0))
        .unwrap_or(0.0);
    let p95 = normal_report
        .p95_ms
        .or_else(|| percentile_ms(&page_turns_ms, 95.0))
        .unwrap_or(0.0);
    let max = normal_report.max_ms.unwrap_or(0.0);
    let fast_p50 = fast_report
        .p50_ms
        .or_else(|| percentile_ms(&fast_page_turns_ms, 50.0))
        .unwrap_or(0.0);
    let fast_p95 = fast_report
        .p95_ms
        .or_else(|| percentile_ms(&fast_page_turns_ms, 95.0))
        .unwrap_or(0.0);

    Ok(PerfBenchReport {
        app: "bilicomics".to_owned(),
        device: device_name,
        backend: backend_name.to_owned(),
        prewarmed_before_bench: normal_report.prewarmed_before_bench,
        logical_size: [log_w, log_h],
        physical_size: [phys_w, phys_h],
        first_screen_ms: round3(first_screen_ms),
        first_screen_waveform: format!("{:?}", first_plan.waveform),
        first_screen_flashing: first_plan.flashing,
        reader_open_ms: round3(reader_open_ms),
        page_turns_ms,
        page_turn_avg_ms: round3(avg),
        page_turn_p50_ms: round3(p50),
        page_turn_p95_ms: round3(p95),
        page_turn_max_ms: round3(max),
        warm_hit_count: normal_report.warm_hit_count,
        cold_miss_count: normal_report.cold_miss_count,
        fast_page_turns_ms,
        fast_page_turn_p50_ms: round3(fast_p50),
        fast_page_turn_p95_ms: round3(fast_p95),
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
