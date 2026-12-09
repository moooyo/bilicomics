//! Zero-Slint standalone native Kindle E-ink manga client (`bilicomics`).
//!
//! Fast zero-clap CLI supporting:
//! - Real Kindle `/dev/fb0` + `evdev` + `KIPC` v2 `SCM_RIGHTS` supervisor FD adoption
//!   + `SysfsFrontlightBackend` + `run_kindle_event_loop_with_stylus` (`--kindle`)
//! - Interactive desktop HTTP E-ink preview (`--preview`, `--preview-addr`)
//! - Deterministic headless rendering & honest continuous-turn benchmarking
//!   (`--capture`, `--bench-perf`, `--exit-after-ms`)
//! - `KHOT0001` hot-pages recording via `kindle_hot_pages::record_current_exe` on exit.

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bilicomics::eink_ui::bench::{run_perf_benchmark, write_perf_report};
use bilicomics::eink_ui::{
    AppConfig, BiliAction, BiliEinkApp, Screen, load_shared_fonts,
};
use bilicomics::platform::DeviceProfile;
use bilicomics::source::BiliClient;
use kindle_eink_ui::{
    DisplayBackend, EinkRuntime, HeadlessBackend, PreviewConfig, RefreshIntent, Rotation,
    ThemeMetrics, serve_preview_with_event_loop,
};
use kindle_hot_pages::{RecordConfig, record_current_exe};
use kindle_hw::profile::DeviceProfile as HwProfile;
use serde::Serialize;

const DEFAULT_PREVIEW_ADDR: &str = "127.0.0.1:7878";
const DEFAULT_DEBUG_KEYWORD: &str = "\u{6d77}\u{8d3c}";

struct CliArgs {
    kindle: bool,
    demo: bool,
    offline: bool,
    debug_source: bool,
    keyword: Option<String>,
    preview_addr: Option<String>,
    screen: Screen,
    device: DeviceProfile,
    data_dir: Option<PathBuf>,
    capture: Option<PathBuf>,
    bench_perf: Option<PathBuf>,
    exit_after_ms: Option<u64>,
    show_help: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            kindle: false,
            demo: false,
            offline: false,
            debug_source: false,
            keyword: None,
            preview_addr: None,
            screen: Screen::Shelf,
            device: DeviceProfile::Scribe,
            data_dir: None,
            capture: None,
            bench_perf: None,
            exit_after_ms: None,
            show_help: false,
        }
    }
}

fn parse_cli_args() -> Result<CliArgs> {
    parse_cli_args_from(env::args_os().skip(1))
}

fn parse_cli_args_from<I, T>(raw_args: I) -> Result<CliArgs>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mut args = CliArgs::default();
    let mut iter = raw_args.into_iter().map(Into::into);
    while let Some(raw) = iter.next() {
        let Some(flag) = raw.to_str() else {
            bail!("non-UTF8 command-line argument");
        };
        match flag {
            "-h" | "--help" => {
                args.show_help = true;
                return Ok(args);
            }
            "--kindle" => args.kindle = true,
            "--demo" => args.demo = true,
            "--offline" => args.offline = true,
            "--debug-source" => args.debug_source = true,
            "--keyword" => {
                let val = iter
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .context("--keyword requires a search query")?;
                args.keyword = Some(val);
            }
            "--preview" => args.preview_addr = Some(DEFAULT_PREVIEW_ADDR.to_owned()),
            "--preview-addr" => {
                let val = iter
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .context("--preview-addr requires a host:port value")?;
                args.preview_addr = Some(val);
            }
            "--screen" => {
                let val = iter
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .context("--screen requires a screen name")?;
                args.screen = Screen::parse(&val)
                    .with_context(|| format!("unknown --screen value: {val}"))?;
            }
            "--device" => {
                let val = iter
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .context("--device requires a profile (scribe|pw6|pw5|scribe2025)")?;
                args.device = DeviceProfile::parse(&val)
                    .with_context(|| format!("unknown --device profile: {val}"))?;
            }
            "--data-dir" => {
                let val = iter.next().context("--data-dir requires a directory path")?;
                args.data_dir = Some(PathBuf::from(val));
            }
            "--capture" => {
                let val = iter.next().context("--capture requires a PNG output path")?;
                args.capture = Some(PathBuf::from(val));
            }
            "--bench-perf" => {
                let val = iter
                    .next()
                    .context("--bench-perf requires a JSON output path")?;
                args.bench_perf = Some(PathBuf::from(val));
            }
            "--exit-after-ms" => {
                let val = iter
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .context("--exit-after-ms requires milliseconds")?;
                args.exit_after_ms = Some(
                    val.parse::<u64>()
                        .with_context(|| format!("invalid --exit-after-ms: {val}"))?,
                );
            }
            other => bail!("unsupported argument: {other}"),
        }
    }
    Ok(args)
}

fn print_usage() {
    println!(
        "bilicomics — Zero-Slint native Kindle E-ink manga client\n\n\
         Usage:\n  bilicomics [OPTIONS]\n\n\
         Options:\n  \
           --kindle                 Run on native Kindle /dev/fb0 + evdev + supervisor IPC\n  \
           --preview                Run interactive desktop HTTP preview on {DEFAULT_PREVIEW_ADDR}\n  \
           --preview-addr <ADDR>    Run interactive desktop HTTP preview on custom host:port\n  \
           --demo                   Load isolated bundled demo manga catalog\n  \
           --offline                Read local metadata/cache without network access\n  \
           --debug-source           Probe live public recommendations + search APIs and print JSON\n  \
           --keyword <QUERY>        Search keyword for --debug-source (default: {DEFAULT_DEBUG_KEYWORD})\n  \
           --screen <NAME>          Initial screen (shelf|explore|search|detail|reader|downloads|account)\n  \
           --device <PROFILE>       Target profile (scribe|pw6|pw5|scribe2025)\n  \
           --data-dir <DIR>         Data & SQLite directory\n  \
           --capture <PNG>          Export rendered screen to grayscale PNG (headless)\n  \
           --bench-perf <JSON>      Measure first-screen + honest continuous manga page turns\n  \
           --exit-after-ms <MS>     Exit automatically after bounded duration\n  \
           -h, --help               Show this help text"
    );
}

#[derive(Debug, Serialize)]
struct DebugSourceSummary {
    recommendations_count: usize,
    search_count: usize,
    first_title: Option<String>,
    elapsed_ms: u64,
    ok: bool,
    error: Option<String>,
}

fn run_debug_source(data_dir: &Path, keyword: Option<&str>) -> Result<ExitCode> {
    let started = Instant::now();
    let query = keyword
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .unwrap_or(DEFAULT_DEBUG_KEYWORD);

    let mut errors: Vec<String> = Vec::new();
    let mut recommendations_count = 0usize;
    let mut search_count = 0usize;
    let mut first_title: Option<String> = None;

    if let Err(err) = std::fs::create_dir_all(data_dir) {
        errors.push(format!("create_data_dir: {err}"));
    }

    let summary = if errors.is_empty() {
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => match BiliClient::new(None, data_dir) {
                Ok(client) => {
                    let (rec_res, search_res) = rt.block_on(async {
                        let rec = client.recommendations().await;
                        let srch = client.search(query, 1, 20).await;
                        (rec, srch)
                    });
                    match rec_res {
                        Ok(comics) => {
                            recommendations_count = comics.len();
                            if first_title.is_none() {
                                first_title = comics.first().map(|c| c.title.clone());
                            }
                        }
                        Err(err) => errors.push(format!("recommendations: {err}")),
                    }
                    match search_res {
                        Ok(comics) => {
                            search_count = comics.len();
                            if let Some(title) = comics.first().map(|c| c.title.clone()) {
                                first_title = Some(title);
                            }
                        }
                        Err(err) => errors.push(format!("search: {err}")),
                    }
                }
                Err(err) => errors.push(format!("client_init: {err}")),
            },
            Err(err) => errors.push(format!("tokio_runtime: {err}")),
        }
        let ok = errors.is_empty() && (recommendations_count > 0 || search_count > 0);
        if !ok && errors.is_empty() {
            errors.push("empty_catalog_response".to_owned());
        }
        DebugSourceSummary {
            recommendations_count,
            search_count,
            first_title,
            elapsed_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            ok,
            error: (!errors.is_empty()).then(|| errors.join("; ")),
        }
    } else {
        DebugSourceSummary {
            recommendations_count: 0,
            search_count: 0,
            first_title: None,
            elapsed_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            ok: false,
            error: Some(errors.join("; ")),
        }
    };

    println!(
        "{}",
        serde_json::to_string_pretty(&summary).context("serialize debug-source summary")?
    );
    Ok(if summary.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn default_data_dir(demo: bool) -> PathBuf {
    if let Some(home) = env::var_os("BILICOMICS_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join("data");
    }
    let suffix = if demo { "bilicomics-demo" } else { "bilicomics" };
    env::temp_dir().join(suffix)
}

fn record_hot_pages(data_dir: &Path) {
    let target_dir = env::var_os("BILICOMICS_APP_CACHE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.to_path_buf());
    let hot_pages_path = target_dir.join("hot-pages.v1");
    let _ = record_current_exe(&hot_pages_path, None, &RecordConfig::default());
}

fn main() -> ExitCode {
    let process_start = Instant::now();
    match run(process_start) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("bilicomics: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(process_start: Instant) -> Result<ExitCode> {
    let cli = parse_cli_args()?;
    if cli.show_help {
        print_usage();
        return Ok(ExitCode::SUCCESS);
    }

    let data_dir = cli
        .data_dir
        .clone()
        .unwrap_or_else(|| default_data_dir(cli.demo));

    if cli.debug_source {
        return run_debug_source(&data_dir, cli.keyword.as_deref());
    }

    let _diag_guard = kindle_diag::init_app_diagnostics(
        &data_dir,
        "bilicomics",
        env!("CARGO_PKG_VERSION"),
        option_env!("GIT_SHA").unwrap_or("dev"),
    );
    let (fonts, font_report) = load_shared_fonts(&data_dir, None);

    if let Some(bind_addr) = cli.preview_addr.clone() {
        let hw_profile = cli.device.to_hw();
        let backend = HeadlessBackend::new_for_profile(hw_profile, Rotation::Deg0, false);
        let geom = backend.geometry();
        let config = AppConfig {
            data_dir: data_dir.clone(),
            device: cli.device,
            demo: cli.demo,
            offline: cli.offline || cli.demo,
            initial_screen: cli.screen,
        };
        let app = BiliEinkApp::new(config, geom);
        let preview_cfg = PreviewConfig {
            bind_addr,
            initial_profile: hw_profile,
            initial_dark_mode: app.core.prefs.dark_mode,
            initial_landscape: false,
        };
        let exit_after_ms = cli.exit_after_ms;
        let refresh_policy = app.core.prefs.to_refresh_policy();
        serve_preview_with_event_loop(app, fonts, preview_cfg, |core| {
            core.runtime_mut().set_refresh_policy(refresh_policy);
            let proxy = core.proxy();
            core.runtime_mut().app_mut().attach_proxy(proxy);
            core.timers_mut().schedule_after(
                2,
                Duration::from_millis(16),
                BiliAction::WarmVisibleCovers,
            );
            if let Some(ms) = exit_after_ms {
                core.timers_mut()
                    .schedule_after(1, Duration::from_millis(ms), BiliAction::Quit);
            }
        })
        .context("run desktop E-ink preview server")?;
        return Ok(ExitCode::SUCCESS);
    }

    if cli.kindle {
        let res = run_kindle(
            cli,
            data_dir.clone(),
            fonts,
            font_report.font_fingerprint,
            process_start,
        );
        record_hot_pages(&data_dir);
        res?;
        return Ok(ExitCode::SUCCESS);
    }

    // Headless execution mode (KSC / KPW6 simulator, PNG capture, honest perf benchmark).
    let hw_profile = cli.device.to_hw();
    let backend = match hw_profile {
        HwProfile::Scribe | HwProfile::Scribe2 | HwProfile::Scribe3 => HeadlessBackend::new_ksc(),
        HwProfile::Paperwhite6 => HeadlessBackend::new_kpw6(),
        other => HeadlessBackend::new_for_profile(other, Rotation::Deg0, false),
    };
    let geom = backend.geometry();
    let config = AppConfig {
        data_dir,
        device: cli.device,
        demo: cli.demo,
        offline: cli.offline || cli.demo,
        initial_screen: cli.screen,
    };
    let app = BiliEinkApp::new(config, geom);
    let theme = ThemeMetrics::for_profile(hw_profile, app.core.prefs.dark_mode);
    let policy = app.core.prefs.to_refresh_policy();
    let mut rt = EinkRuntime::new(app, backend, theme)
        .with_fonts(fonts)
        .with_refresh_policy(policy);

    if let Some(bench_path) = cli.bench_perf.as_deref() {
        let report = run_perf_benchmark(&mut rt, "headless", process_start)?;
        write_perf_report(bench_path, &report)?;
        println!(
            "bilicomics [headless {}]: first_screen={:.2}ms p50={:.2}ms p95={:.2}ms warm={} cold={} non_flashing={}",
            report.device,
            report.first_screen_ms,
            report.page_turn_p50_ms,
            report.page_turn_p95_ms,
            report.warm_hit_count,
            report.cold_miss_count,
            report.all_non_flashing
        );
        return Ok(ExitCode::SUCCESS);
    }

    let _ = rt
        .render_frame(RefreshIntent::Auto)
        .context("render initial headless frame")?;

    if let Some(capture_path) = cli.capture.as_deref() {
        rt.backend()
            .write_png(capture_path)
            .with_context(|| format!("write capture PNG {}", capture_path.display()))?;
    }

    if let Some(ms) = cli.exit_after_ms
        && ms > 0
    {
        std::thread::sleep(Duration::from_millis(ms.min(5_000)));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(target_os = "linux")]
fn run_kindle(
    cli: CliArgs,
    data_dir: PathBuf,
    fonts: kindle_eink_ui::FontRegistry,
    font_fingerprint: u64,
    process_start: Instant,
) -> Result<()> {
    use std::sync::Arc;

    use kindle_eink_ui::{
        EventLoopCore, FrontlightControl, KindleRunConfig, SysfsFrontlightBackend,
        open_hardware_with_supervisor, run_kindle_event_loop_with_stylus,
    };
    use kindle_hw::frontlight::LightCapabilities;

    let run_cfg = KindleRunConfig::default();
    let mut hw =
        open_hardware_with_supervisor(&run_cfg).context("open Kindle hardware + supervisor IPC")?;
    let obs = hw.backend.observation();
    let geom = hw.backend.geometry();
    let detected_profile = if obs.xres.max(obs.yres) >= 2000 {
        HwProfile::Scribe
    } else {
        HwProfile::Paperwhite6
    };
    let landscape = matches!(geom.rotation, Rotation::Deg90 | Rotation::Deg270);
    let config = AppConfig {
        data_dir,
        device: if detected_profile.is_scribe() {
            DeviceProfile::Scribe
        } else {
            DeviceProfile::Paperwhite6
        },
        demo: cli.demo,
        offline: cli.offline || cli.demo,
        initial_screen: cli.screen,
    };
    let app = BiliEinkApp::new(config, geom);
    let dark_mode = app.core.prefs.dark_mode;
    let policy = app.core.prefs.to_refresh_policy();
    let theme = ThemeMetrics::for_profile_oriented(detected_profile, landscape, dark_mode);
    let mut rt = EinkRuntime::new(app, hw.backend, theme)
        .with_fonts(fonts)
        .with_refresh_policy(policy);

    if let Some(bench_path) = cli.bench_perf.as_deref() {
        let report = run_perf_benchmark(&mut rt, "kindle_fb", process_start)?;
        if font_fingerprint != 0 && rt.fonts().atlas().misses() > 0 {
            let _ = rt.fonts().save_warm_cache(
                &rt.app().core.config.data_dir.join("eink-glyph-cache.bin"),
                font_fingerprint,
                256,
            );
        }
        write_perf_report(bench_path, &report)?;
        println!(
            "bilicomics [kindle_fb {}]: first_screen={:.2}ms gc16_p50={:.2}ms gc16_p95={:.2}ms fast_{}_p50={:.2}ms non_flashing={}",
            report.device,
            report.first_screen_ms,
            report.page_turn_p50_ms,
            report.page_turn_p95_ms,
            report.fast_waveform,
            report.fast_page_turn_p50_ms,
            report.all_non_flashing
        );
        return Ok(());
    }

    let mut core = EventLoopCore::new(rt)
        .context("initialize EventLoopCore")?
        .with_initial_refresh_intent(RefreshIntent::FastFirstScreen { fast_text: true })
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

    // Attach asynchronous SysfsFrontlightBackend so UI brightness/warmth updates hit hardware.
    if hw.profile.has_frontlight()
        && let Some(sysfs_fl) = SysfsFrontlightBackend::discover()
    {
        let sys_caps = sysfs_fl.capabilities();
        let caps = LightCapabilities {
            brightness: hw.profile.has_frontlight() && sys_caps.brightness,
            warmth: hw.profile.has_warmth() && sys_caps.warmth,
        };
        if let Ok(mut fl) = FrontlightControl::with_worker(caps, Arc::new(sysfs_fl)) {
            let _ = fl.request_query();
            core = core.with_frontlight(fl);
        }
    }

    // Apply initial HelloSnapshot from supervisor if already received during open.
    if let Some(hello) = &hw.initial_hello
        && let Some(reply) = core.handle_supervisor_message(hello)?
        && let Some(sup) = &hw.supervisor
    {
        sup.send(&reply)?;
    }

    // Wire non-blocking online backend actor via AppProxy (WakePipe).
    let proxy = core.proxy();
    core.runtime_mut().app_mut().attach_proxy(proxy);

    // Decode any uncached shelf PNG covers immediately after Frame #1 paints.
    core.timers_mut()
        .schedule_after(2, Duration::from_millis(16), BiliAction::WarmVisibleCovers);

    if let Some(ms) = cli.exit_after_ms {
        core.timers_mut()
            .schedule_after(1, Duration::from_millis(ms), BiliAction::Quit);
    }

    run_kindle_event_loop_with_stylus(
        &mut core,
        hw.touch.as_mut(),
        hw.stylus.as_mut(),
        hw.supervisor.as_ref(),
    )
    .context("run native Kindle event loop")?;

    if font_fingerprint != 0 && core.runtime().fonts().atlas().misses() > 0 {
        let _ = core.runtime().fonts().save_warm_cache(
            &core
                .runtime()
                .app()
                .core
                .config
                .data_dir
                .join("eink-glyph-cache.bin"),
            font_fingerprint,
            256,
        );
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn run_kindle(
    _cli: CliArgs,
    _data_dir: PathBuf,
    _fonts: kindle_eink_ui::FontRegistry,
    _font_fingerprint: u64,
    _process_start: Instant,
) -> Result<()> {
    bail!("--kindle requires a Linux Kindle framebuffer target")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_debug_source_cli_flags() {
        let cli = parse_cli_args_from([
            "--debug-source",
            "--keyword",
            "naruto",
            "--data-dir",
            "/tmp/bili-debug",
        ])
        .unwrap();
        assert!(cli.debug_source);
        assert_eq!(cli.keyword.as_deref(), Some("naruto"));
        assert_eq!(cli.data_dir, Some(PathBuf::from("/tmp/bili-debug")));

        let cli_default = parse_cli_args_from(["--debug-source"]).unwrap();
        assert!(cli_default.debug_source);
        assert!(cli_default.keyword.is_none());
    }
}
