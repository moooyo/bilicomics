use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use bilicomics::{
    app::{App, AppOptions, PreparedApp, PreparedAppMetadata},
    fonts::{Fonts, PreparedFont},
    native_presentation::{NativeOutputMode, NativePortraitDirection, NativeResumePresentation},
    performance::startup_profile,
    platform::{self, DeviceProfile, Platform, RefreshReason},
    power_events::{PowerAck, PowerEvent, SignalBridge},
    ui::{
        AccountModel, AppWindow, AuthModel, CatalogModel, DownloadModel, KindleTheme, PurchaseModel,
        ReaderModel, ShellModel, SleepScreenModel, Theme,
    },
};
use clap::Parser;
use serde::Deserialize;
use slint::{ComponentHandle, Model};

mod runtime_wakeup;
mod sleep_cover_runtime;
mod startup_admission;
#[cfg(all(feature = "kindle", target_os = "linux"))]
mod prepared_handoff;
#[cfg(all(feature = "kindle", target_os = "linux"))]
mod shelf_render_trace;
use runtime_wakeup::{RuntimeWake, StartupContinuation, TraceMoment, trace_moment};
use sleep_cover_runtime::{CoverProgress, SleepCoverRuntime};
use startup_admission::{
    CoverPreparationGate, StartupAdmission, StartupLifetime, StartupUiTurn, complete_after_cover_admission,
};
#[cfg(all(feature = "kindle", target_os = "linux"))]
use startup_admission::CoverAdmission;

#[derive(Debug, Parser)]
#[command(
    name = "bilicomics",
    version,
    about = "Independent Bilibili Comics client for Kindle"
)]
struct Arguments {
    /// Select a design profile, not a declaration of hardware compatibility.
    #[arg(long, default_value = "pw5")]
    device: DeviceProfile,
    /// Use the approved native Kindle framebuffer and input adapter.
    #[arg(long)]
    kindle: bool,
    /// Store account state, downloads, and preferences in this directory.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Use isolated design fixtures with no authenticated network operations.
    #[arg(long)]
    demo: bool,
    /// Read local metadata and cached content without network requests.
    #[arg(long)]
    offline: bool,
    /// Start at a named route when local data is available.
    #[arg(long, default_value = "")]
    screen: String,
    /// Use a landscape desktop preview of the selected profile.
    #[arg(long)]
    landscape: bool,
    /// Save the final application window as a PNG.
    #[arg(long)]
    capture: Option<PathBuf>,
    /// Save two real startup frames before attachment completes.
    #[arg(long)]
    capture_startup: Option<PathBuf>,
    /// Replay timed intents; their clock begins when the application is ready.
    #[arg(long)]
    actions: Option<PathBuf>,
    /// Quit after a bounded duration following application readiness.
    #[arg(long)]
    exit_after_ms: Option<u64>,
    /// Delay only the isolated demonstration worker for startup verification.
    #[arg(long, hide = true)]
    startup_delay_ms: Option<u64>,
    /// Keep isolated startup fixtures on the original serial preparation path.
    #[arg(long, hide = true, requires_all = ["demo", "offline"])]
    serial_startup_preparation: bool,
    /// Record power transitions without credentials or network payloads.
    #[arg(long)]
    lifecycle_trace: Option<PathBuf>,
    /// Record bounded diagnostic stage timing in a new private JSONL file.
    #[arg(long, hide = true, conflicts_with_all = ["relay_power_events", "capture_native_display", "probe_native_portrait_framebuffer"])]
    performance_trace: Option<PathBuf>,
    /// Record the first qualifying native Shelf draw and framebuffer submission.
    #[arg(long, hide = true, requires = "kindle", conflicts_with_all = ["actions", "performance_trace", "relay_power_events", "capture_native_display", "probe_native_portrait_framebuffer"])]
    shelf_render_trace: Option<PathBuf>,
    /// Save the software startup State producer and receive clocks after a successful Shelf run.
    #[arg(long, hide = true, requires_all = ["kindle", "shelf_render_trace"], conflicts_with = "lifecycle_trace")]
    prepared_handoff_trace: Option<PathBuf>,
    /// Write a bounded timing sidecar after an ordinary offline native Shelf exits.
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    #[arg(long, hide = true, requires_all = ["kindle", "offline", "shelf_render_trace"],
        conflicts_with_all = ["demo", "screen", "lifecycle_trace", "prepared_handoff_trace", "serial_shelf_render", "capture", "capture_startup"])]
    startup_phases: Option<PathBuf>,
    /// Keep the native startup Shelf on the wait-before-render path for diagnostics.
    #[arg(long, hide = true, requires_all = ["kindle", "shelf_render_trace"])]
    serial_shelf_render: bool,
    /// Relay bounded native power records without initializing application services.
    #[arg(long, hide = true)]
    relay_power_events: bool,
    /// Capture one owned native-state transaction without starting application services.
    #[arg(long, hide = true, conflicts_with_all = ["relay_power_events", "probe_native_portrait_framebuffer"])]
    capture_native_display: bool,
    /// Observe read-only portrait metadata inside the owning launcher's bounded group.
    #[arg(long, hide = true, conflicts_with = "relay_power_events")]
    probe_native_portrait_framebuffer: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptAction {
    at_ms: u64,
    section: String,
    action: String,
    #[serde(default)]
    value: String,
}

type Application = Rc<RefCell<App>>;

#[derive(Default)]
struct RuntimeControl {
    application: RefCell<Option<Application>>,
    suspended: Cell<bool>,
    quitting: Cell<bool>,
    native_epdc_mode: Cell<Option<NativeOutputMode>>,
}

#[derive(Clone)]
enum DisplayPower {
    Desktop,
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    Kindle(slint_backend_kindle::DisplayLifecycleHandle),
}

struct NativeResumeFramebuffer {
    rotation: u32,
    output_inverted: Option<bool>,
    holding_direction: Option<NativePortraitDirection>,
}

impl DisplayPower {
    fn supports_sleep_cover(&self) -> bool {
        match self {
            Self::Desktop => false,
            #[cfg(all(feature = "kindle", target_os = "linux"))]
            Self::Kindle(_) => true,
        }
    }

    fn request_sleep_presentation(&self) -> Result<u64> {
        match self {
            Self::Desktop => bail!("The desktop display cannot acknowledge a physical sleep cover"),
            #[cfg(all(feature = "kindle", target_os = "linux"))]
            Self::Kindle(handle) => handle.request_sleep_presentation().map_err(Into::into),
        }
    }

    fn sleep_presentation_completed(&self, token: u64) -> Result<bool> {
        match self {
            Self::Desktop => {
                let _ = token;
                bail!("The desktop display cannot acknowledge a physical sleep cover")
            }
            #[cfg(all(feature = "kindle", target_os = "linux"))]
            Self::Kindle(handle) => handle.sleep_presentation_completed(token).map_err(Into::into),
        }
    }

    fn probe_native_resume_framebuffer(
        &self,
        framebuffer_scanout: bool,
    ) -> Result<(u32, NativeResumeFramebuffer)> {
        match self {
            Self::Desktop => {
                let _ = framebuffer_scanout;
                bail!("Native framebuffer observation requires the Kindle display backend")
            }
            #[cfg(all(feature = "kindle", target_os = "linux"))]
            Self::Kindle(handle) => {
                let observation = handle.probe_native_framebuffer()?;
                let holding_direction = if framebuffer_scanout {
                    handle.probe_native_portrait_pose()?.map(|orientation| match orientation {
                        slint_backend_kindle::NativePortraitOrientation::Up => NativePortraitDirection::Up,
                        slint_backend_kindle::NativePortraitOrientation::Down => NativePortraitDirection::Down,
                    })
                } else {
                    None
                };
                Ok((observation.rotation, NativeResumeFramebuffer {
                    rotation: observation.rotation,
                    output_inverted: Some(observation.inverted_gray8()),
                    holding_direction,
                }))
            }
        }
    }
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    fn set_native_portrait_direction(
        &self,
        direction: NativePortraitDirection,
        raw_rotation: u32,
        framebuffer_scanout: bool,
    ) -> Result<()> {
        self.set_native_portrait_presentation(direction, direction, raw_rotation, framebuffer_scanout)
    }

    fn set_native_portrait_presentation(
        &self,
        holding_direction: NativePortraitDirection,
        scanout_direction: NativePortraitDirection,
        raw_rotation: u32,
        framebuffer_scanout: bool,
    ) -> Result<()> {
        match self {
            Self::Desktop => {
                let _ = (holding_direction, scanout_direction, raw_rotation, framebuffer_scanout);
                Ok(())
            }
            #[cfg(all(feature = "kindle", target_os = "linux"))]
            Self::Kindle(handle) => {
                let orientation = |direction| match direction {
                    NativePortraitDirection::Up => {
                        slint_backend_kindle::NativePortraitOrientation::Up
                    }
                    NativePortraitDirection::Down => {
                        slint_backend_kindle::NativePortraitOrientation::Down
                    }
                };
                let staged = if framebuffer_scanout {
                    let observed = handle.probe_native_framebuffer()?;
                    anyhow::ensure!(
                        observed.rotation == raw_rotation,
                        "Native framebuffer rotation changed before portrait calibration"
                    );
                    handle.set_native_framebuffer_portrait_calibration(
                        orientation(holding_direction),
                        orientation(scanout_direction),
                        observed,
                    )
                } else {
                    handle.set_native_portrait_orientation(orientation(scanout_direction))
                };
                staged.map_err(Into::into)
            }
        }
    }
    fn set_output_inverted(&self, inverted: bool) -> Result<()> {
        match self {
            Self::Desktop => {
                let _ = inverted;
                Ok(())
            }
            #[cfg(all(feature = "kindle", target_os = "linux"))]
            Self::Kindle(handle) => handle.set_output_inverted(inverted).map_err(Into::into),
        }
    }
    fn suspend(&self) -> Result<()> {
        match self {
            Self::Desktop => Ok(()),
            #[cfg(all(feature = "kindle", target_os = "linux"))]
            Self::Kindle(handle) => handle.suspend().map_err(Into::into),
        }
    }
    fn resume(&self) -> Result<()> {
        match self {
            Self::Desktop => Ok(()),
            #[cfg(all(feature = "kindle", target_os = "linux"))]
            Self::Kindle(handle) => handle.resume().map_err(Into::into),
        }
    }
}

enum StartupEvent {
    Font(PreparedFont, TraceMoment),
    State(PreparedApp, TraceMoment),
    Stage(&'static str, TraceMoment),
    SkipDirectShelf,
    Failed(String),
}

/// Sendable worker inputs; the receiver retains no UI-thread-only handle.
#[derive(Clone)]
struct StartupWorkers {
    admission: StartupAdmission,
    handle: tokio::runtime::Handle,
    options: AppOptions,
    native: bool,
    delay_ms: u64,
    cancelled: Arc<AtomicBool>,
    sender: mpsc::Sender<StartupEvent>,
    wake: RuntimeWake,
    trace_path: Option<PathBuf>,
    covers: Option<CoverPreparationGate>,
    primary_fonts_only: bool,
    direct_demo_shelf: bool,
}

impl StartupWorkers {
    fn start(&self) -> bool {
        self.admission.start_once(|| {
            let started = trace_moment();
            startup_profile::mark_at("workers_admitted", started.monotonic_ns);
            record_startup_stage(self.trace_path.as_deref(), "workers_started", started, None);
            if let Some(covers) = self.covers.as_ref() {
                start_overlapped_startup_workers(&self.handle, self.options.clone(), self.native,
                    self.delay_ms, self.cancelled.clone(), self.sender.clone(), self.wake.clone(),
                    self.trace_path.is_some(), covers.clone(), self.primary_fonts_only,
                    self.direct_demo_shelf);
            } else {
                start_startup_workers(&self.handle, self.options.clone(),
                    self.delay_ms, self.cancelled.clone(), self.sender.clone(), self.wake.clone(),
                    self.trace_path.is_some());
            }
        })
    }

    #[cfg(all(feature = "kindle", target_os = "linux"))]
    fn wait_for_initial_send(
        &self,
        lifetime: &mut StartupLifetime,
        receiver: mpsc::Receiver<bilicomics::performance::native_trace::FirstFrameNotice>,
    ) -> std::io::Result<()> {
        let handle = self.handle.clone();
        let workers = self.clone();
        lifetime.wait_for_signal(receiver, move |notice| {
            if let Some(ns) = notice.accepted_monotonic_ns {
                startup_profile::mark_at("loading_send_accepted", Some(ns));
            }
            // The notice admits ordinary cached-cover work without a trace clock;
            // metadata and the UI yield still gate attachment.
            handle.spawn(async move {
                workers.start();
                if !workers.options.demo && !workers.cancelled.load(Ordering::Acquire)
                    && let Some(covers) = workers.covers.as_ref()
                {
                    covers.release(CoverAdmission::InitialSend);
                }
            });
        })
    }
}

impl Arguments {
    /// Fast-path CLI parser for ordinary Kindle production launches
    /// (`--kindle --device PROFILE --data-dir PATH` plus optional `--offline`,
    /// `--demo`, `--landscape`, `--screen SCREEN`). Avoids constructing the
    /// full `clap` command/help tree on cold startup while falling back to
    /// `clap::Parser::parse()` for any diagnostic, capture, or help flags.
    fn parse_fast() -> Self {
        Self::try_parse_fast_from(std::env::args_os()).unwrap_or_else(Self::parse)
    }

    fn try_parse_fast_from<I, T>(args: I) -> Option<Self>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString>,
    {
        let mut iter = args.into_iter().map(Into::into);
        let _argv0 = iter.next()?;
        let mut parsed = Self {
            device: DeviceProfile::Paperwhite5,
            kindle: false,
            data_dir: None,
            demo: false,
            offline: false,
            screen: String::new(),
            landscape: false,
            capture: None,
            capture_startup: None,
            actions: None,
            exit_after_ms: None,
            startup_delay_ms: None,
            serial_startup_preparation: false,
            lifecycle_trace: None,
            performance_trace: None,
            shelf_render_trace: None,
            prepared_handoff_trace: None,
            #[cfg(all(feature = "kindle", target_os = "linux"))]
            startup_phases: None,
            serial_shelf_render: false,
            relay_power_events: false,
            capture_native_display: false,
            probe_native_portrait_framebuffer: false,
        };
        let mut seen_device = false;
        let mut seen_data_dir = false;
        let mut seen_screen = false;
        while let Some(arg) = iter.next() {
            let text = arg.to_str()?;
            match text {
                "--kindle" => {
                    if parsed.kindle { return None; }
                    parsed.kindle = true;
                }
                "--demo" => {
                    if parsed.demo { return None; }
                    parsed.demo = true;
                }
                "--offline" => {
                    if parsed.offline { return None; }
                    parsed.offline = true;
                }
                "--landscape" => {
                    if parsed.landscape { return None; }
                    parsed.landscape = true;
                }
                "--device" => {
                    if seen_device { return None; }
                    let val = iter.next()?;
                    let profile = DeviceProfile::parse(val.to_str()?)?;
                    if profile.id() != val.to_str()? { return None; }
                    parsed.device = profile;
                    seen_device = true;
                }
                "--data-dir" => {
                    if seen_data_dir { return None; }
                    let val = iter.next()?;
                    if val.to_str().is_some_and(|s| s.starts_with('-')) { return None; }
                    parsed.data_dir = Some(PathBuf::from(val));
                    seen_data_dir = true;
                }
                "--screen" => {
                    if seen_screen { return None; }
                    let val = iter.next()?;
                    let s = val.to_str()?;
                    if s.starts_with('-') { return None; }
                    parsed.screen = s.to_owned();
                    seen_screen = true;
                }
                _ => return None,
            }
        }
        Some(parsed)
    }
}

fn main() -> std::process::ExitCode {
    runtime_wakeup::initialize_trace_clock();
    let result = run(Arguments::parse_fast());
    bilicomics::performance::finish();
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bilicomics: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(arguments: Arguments) -> Result<()> {
    if arguments.relay_power_events {
        return bilicomics::power_events::relay_native_power_events();
    }
    if arguments.capture_native_display {
        if !arguments.kindle || arguments.demo {
            bail!("Native display capture requires an approved native launcher");
        }
        let record = platform::capture_native_display_record(arguments.device)
            .context("Capture the owning launcher's native display state")?;
        println!("{record}");
        return Ok(());
    }
    if arguments.probe_native_portrait_framebuffer {
        if !arguments.kindle || arguments.demo {
            bail!("Native portrait observation requires an approved native launcher");
        }
        let record = platform::native_portrait_framebuffer_record(arguments.device)
            .context("Observe read-only native portrait metadata")?;
        println!("{record}");
        return Ok(());
    }
    if let Some(path) = arguments.performance_trace.as_deref() {
        if arguments.lifecycle_trace.as_deref() == Some(path) {
            eprintln!("bilicomics: performance diagnostics disabled because output files overlap");
        } else if let Err(error) = bilicomics::performance::configure(path) {
            eprintln!("bilicomics: performance diagnostics unavailable: {:?}", error.kind());
        }
    }
    if let Some(path) = arguments.shelf_render_trace.as_deref() {
        if arguments.lifecycle_trace.as_deref() == Some(path) {
            eprintln!("bilicomics: Shelf render diagnostics disabled because output files overlap");
        } else if let Err(error) = bilicomics::performance::configure_shelf_render(path) {
            eprintln!("bilicomics: Shelf render diagnostics unavailable: {:?}", error.kind());
        }
    }
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    if let Some(path) = arguments.startup_phases.as_deref() {
        if !bilicomics::performance::shelf_render_enabled() {
            bail!("Startup phases require active Shelf render diagnostics");
        }
        startup_profile::configure(path, arguments.shelf_render_trace.as_deref().expect("Shelf trace argument"))?;
        startup_profile::mark_at("process_enter", runtime_wakeup::process_entry_moment().monotonic_ns);
    }
    if arguments.serial_shelf_render && !bilicomics::performance::shelf_render_enabled() {
        bail!("Serial Shelf rendering requires active Shelf render diagnostics");
    }
    if arguments.kindle && arguments.landscape {
        bail!(
            "Native landscape needs an approved rotation adapter; use the desktop landscape preview"
        );
    }
    if arguments.startup_delay_ms.is_some() && !arguments.demo {
        bail!("A controlled startup delay requires isolated demonstration data");
    }
    if arguments
        .startup_delay_ms
        .is_some_and(|delay| delay > 10_000)
    {
        bail!("The controlled startup delay must not exceed ten seconds");
    }
    record_startup_stage(arguments.lifecycle_trace.as_deref(), "process_enter",
        runtime_wakeup::process_entry_moment(), None);
    let data_dir = arguments
        .data_dir
        .clone()
        .map(Ok)
        .unwrap_or_else(default_data_dir)?;
    let mut signals = SignalBridge::install().context("Install lifecycle signal delivery")?;
    let native_presentation = if arguments.kindle {
        Some(
            signals
                .native_presentation_context()
                .context("Native output requires an owned launcher mode snapshot")?,
        )
    } else {
        None
    };
    let native_context = startup_profile::span("native_context");
    let startup_native_mode = native_presentation
        .as_ref()
        .map(|context| context.startup_mode())
        .transpose()
        .context("Read the native startup output mode before acquiring display or input")?;
    if let Some(context) = native_presentation.as_ref() {
        context
            .startup_portrait_calibration()
            .context("Require a protected startup portrait calibration before native I/O")?;
    }
    let platform = Arc::new(Platform::new(arguments.device, arguments.kindle)?);
    startup_profile::finish(native_context, "ok");
    let backend_setup = startup_profile::span("backend_setup");
    let framebuffer_portrait = platform.uses_calibrated_framebuffer_portrait();
    if arguments.kindle {
        bilicomics::performance::startup("backend_install_begin", &());
    }

    // Install once with a tiny real font, before starting any worker or signal reader.
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    let native_backend = if arguments.kindle {
        Some(platform::install_kindle_backend(Fonts::bootstrap_bytes())?)
    } else {
        None
    };
    if arguments.kindle {
        bilicomics::performance::startup("backend_installed", &());
    }
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    if let Some(backend) = native_backend.as_ref()
        && let Some((vw, vh)) = platform.native_viewport_size()
    {
        backend
            .render_handle()
            .preallocate_scene((vw as usize).saturating_mul(vh as usize), true);
    }
    let early_direct_shelf_demo = arguments.demo
        && arguments.capture_startup.is_none()
        && arguments.startup_delay_ms.is_none()
        && arguments.lifecycle_trace.is_none()
        && arguments.prepared_handoff_trace.is_none();
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    if arguments.capture.is_none() {
        if let Some(backend) = native_backend.as_ref() {
            struct KindleDirectReaderSink {
                handle: slint_backend_kindle::DirectReaderFrameHandle,
                state: std::sync::Mutex<(u64, Option<(u32, u32, usize)>)>,
            }
            impl bilicomics::platform::DirectReaderFrameSink for KindleDirectReaderSink {
                fn set_direct_reader_frame(&self, frame: Option<bilicomics::platform::DirectReaderFrame>) {
                    let next_key = frame.as_ref().map(|f| (f.width, f.height, Arc::as_ptr(&f.luma) as usize));
                    let generation = {
                        let mut guard = self.state.lock().expect("direct reader sink lock poisoned");
                        if guard.1 != next_key {
                            guard.0 = guard.0.wrapping_add(1);
                            guard.1 = next_key;
                        }
                        guard.0
                    };
                    self.handle.set(frame.map(|frame| slint_backend_kindle::DirectGrayFrame {
                        pixels: frame.luma,
                        width: frame.width,
                        height: frame.height,
                        paper: 255,
                        generation,
                    }));
                }
            }
            platform.set_direct_reader_frame_sink(Arc::new(KindleDirectReaderSink {
                handle: backend.direct_reader_frame_handle(),
                state: std::sync::Mutex::new((0, None)),
            }))?;
        }
    }
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    let startup_native_mode = if let Some(backend) = native_backend.as_ref() {
        let lifecycle = backend.lifecycle_handle();
        let context = native_presentation
            .as_ref()
            .context("Native presentation context is unavailable")?;
        let observed = context
            .observe_startup_portrait(|| {
                let framebuffer = lifecycle.probe_native_framebuffer()?;
                Ok((framebuffer.rotation, framebuffer))
            })
            .context("Match the pre-takeover portrait calibration to the current framebuffer")?;
        let framebuffer_mode = Some(observed.framebuffer.inverted_gray8());
        context
            .publish_framebuffer_capability(framebuffer_mode.is_some())
            .context("Publish the native output observation capability")?;
        let supervised_mode = match observed.presentation {
            NativeResumePresentation::Observed(mode) => Some(mode),
            NativeResumePresentation::FramebufferProbe => None,
        };
        let mode = framebuffer_mode
            .map(native_mode_from_inversion)
            .or(supervised_mode)
            .context("Native startup output mode is unavailable")?;
        DisplayPower::Kindle(lifecycle.clone())
            .set_native_portrait_direction(observed.direction, observed.framebuffer.rotation, framebuffer_portrait)
            .context("Stage the trusted native startup portrait direction")?;
        lifecycle
            .set_output_inverted(mode.inverted())
            .context("Configure native startup output compensation")?;
        platform.set_refresh_sink(Arc::new(platform::KindleRefreshSink::new(
            backend.refresh_handle(),
        )))?;
        platform.set_dithering_sink(Arc::new(platform::KindleDitheringSink::new(
            backend.dithering_handle(),
        )))?;
        Some(mode)
    } else {
        startup_native_mode
    };
    if !arguments.kindle {
        #[cfg(feature = "desktop")]
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("software".into())
            .select()
            .context("Select the desktop software renderer")?;
        #[cfg(not(feature = "desktop"))]
        bail!("The desktop backend is disabled in this executable");
    }
    startup_profile::finish(backend_setup, "ok");
    let window_setup = startup_profile::span("window_setup");
    let ui = AppWindow::new().context("Create the startup window")?;
    bilicomics::performance::startup("window_constructed", &());
    platform::configure_window(ui.window(), &platform)?;
    let (mut width, mut height) = arguments.device.logical_size();
    if arguments.landscape {
        std::mem::swap(&mut width, &mut height);
    }
    let scribe = arguments.device.is_scribe();
    ui.global::<Theme>().set_scribe(scribe);
    ui.global::<KindleTheme>().set_scribe(scribe);
    ui.global::<ShellModel>().set_landscape(arguments.landscape);
    ui.global::<ShellModel>().set_demo(arguments.demo);
    ui.global::<ShellModel>().set_booting(true);
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    let handoff = arguments.prepared_handoff_trace.as_deref()
        .zip(arguments.shelf_render_trace.as_deref())
        .filter(|_| bilicomics::performance::shelf_render_enabled())
        .and_then(|(sidecar, shelf_trace)| match prepared_handoff::PreparedHandoff::new(sidecar, shelf_trace) {
            Ok(handoff) => Some(Arc::new(handoff)),
            Err(error) => {
                eprintln!("bilicomics: prepared handoff diagnostics unavailable: {:?}", error.kind());
                None
            }
        });
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    let first_frame_signal = bilicomics::performance::native_trace::FirstFrameSignalHandle::default();
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    let shared_shelf_scene = bilicomics::performance::native_trace::SharedShelfScene::default();
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    if let Some(backend) = native_backend.as_ref() {
        shelf_render_trace::install_unified_observer(
            backend,
            first_frame_signal.clone(),
            shared_shelf_scene.clone(),
            handoff.clone(),
            platform.reader_performance_operation_slot(),
            arguments.startup_phases.is_some(),
        );
    }
    Fonts::register_bootstrap(&ui)?;
    startup_profile::finish(window_setup, "ok");
    bilicomics::performance::startup("bootstrap_font_registered", &());
    let wake = RuntimeWake::new(ui.as_weak());
    if !arguments.kindle {
        ui.window()
            .set_size(slint::LogicalSize::new(width as f32, height as f32));
    }
    let display_power = DisplayPower::Desktop;
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    let display_power = native_backend
        .as_ref()
        .map(|backend| DisplayPower::Kindle(backend.lifecycle_handle()))
        .unwrap_or(display_power);

    let control = Rc::new(RuntimeControl::default());
    control.native_epdc_mode.set(startup_native_mode);
    let bootstrap_exit = control.clone();
    ui.global::<ShellModel>().on_action(move |action, _| {
        if action == "exit" && !bootstrap_exit.suspended.get() {
            bootstrap_exit.quitting.set(true);
            let _ = slint::quit_event_loop();
        }
    });
    let power_control = control.clone();
    let power_ui = ui.as_weak();
    let power_wake = wake.clone();
    let trace_path = arguments.lifecycle_trace.clone();
    let sleep_cover_context = signals.sleep_cover_context();
    let mut sleep_cover = SleepCoverRuntime::default();
    signals.start(move |event| {
        // Release the application borrow before native pointer cancellation can
        // emit widget callbacks. Their application intent gate is already set.
        let application = power_control.application.borrow().clone();
        let Some(ui) = power_ui.upgrade() else { return Ok(PowerAck::saved()); };
        let mut resume_stages = Vec::new();
        let acknowledgement = match event {
            PowerEvent::Suspend => {
                power_control.suspended.set(true);
                ui.global::<ShellModel>().set_suspended(true);
                if let Some(app) = &application { app.borrow_mut().begin_suspend_intent_gate(); }
                let requested_cover = if display_power.supports_sleep_cover()
                    && application.as_ref().is_some_and(|app| app.borrow().sleep_cover_enabled())
                {
                    sleep_cover_context.as_ref().map(|context| context.requested()).transpose()
                } else {
                    Ok(None)
                };
                let progress = match requested_cover {
                    Ok(request) => sleep_cover.poll(request.flatten(), Instant::now(), || {
                        application.as_ref().context("The sleep application is unavailable")?
                            .borrow_mut().show_sleep_screen()?;
                        display_power.request_sleep_presentation()
                    }, |token| display_power.sleep_presentation_completed(token)),
                    Err(error) => Err(error),
                };
                let cover_presented = match progress {
                    Ok(CoverProgress::Pending) => return Ok(PowerAck::deferred()),
                    Ok(CoverProgress::Presented(elapsed)) => {
                        eprintln!("bilicomics: sleep cover presented {} ms after application sleep handling began", elapsed.as_millis());
                        true
                    }
                    Ok(CoverProgress::Stock) => {
                        if let Some(app) = &application { app.borrow_mut().hide_sleep_screen(); }
                        false
                    }
                    Err(error) => {
                        eprintln!("bilicomics: sleep cover unavailable; retaining native screensaver handoff: {error:#}");
                        sleep_cover.cancel();
                        if let Some(app) = &application { app.borrow_mut().hide_sleep_screen(); }
                        false
                    }
                };
                display_power.suspend().context("Release native input and display for screensaver")?;
                let checkpoint = application.as_ref().map(|app| app.borrow_mut().suspend()).transpose();
                if let Err(error) = &checkpoint { eprintln!("bilicomics: sleep checkpoint failed: {error:#}"); }
                let ack = if checkpoint.is_ok() { PowerAck::saved() } else { PowerAck::checkpoint_error() };
                ack.with_sleep_cover(cover_presented)
            }
            PowerEvent::Resume => {
                capture_resume_stage(&mut resume_stages, trace_path.is_some(), "callback_received");
                sleep_cover.cancel();
                if let Some(app) = &application { app.borrow_mut().hide_sleep_screen(); }
                if let Some(context) = native_presentation.as_ref() {
                    power_control.native_epdc_mode.set(None);
                    let observed = context.observe_resume_portrait(|| display_power.probe_native_resume_framebuffer(framebuffer_portrait))
                        .context("Resolve the current portrait resume from a fresh framebuffer observation")?;
                    let mode = match observed.presentation {
                        NativeResumePresentation::Observed(mode) => mode,
                        NativeResumePresentation::FramebufferProbe => {
                            let inverted = observed.framebuffer.output_inverted
                                .context("The previously advertised kernel output observation is no longer supported")?;
                            native_mode_from_inversion(inverted)
                        }
                    };
                    let holding = observed.framebuffer.holding_direction.unwrap_or(observed.direction);
                    display_power.set_native_portrait_presentation(holding, observed.direction, observed.framebuffer.rotation, framebuffer_portrait)
                        .context("Stage native portrait direction before reacquiring input")?;
                    capture_native_portrait_stage(&mut resume_stages, trace_path.is_some(),
                        holding, observed.direction, observed.framebuffer.holding_direction.is_some());
                    display_power.set_output_inverted(mode.inverted())
                        .context("Configure native resume output compensation before reacquiring input")?;
                    power_control.native_epdc_mode.set(Some(mode));
                }
                capture_resume_stage(&mut resume_stages, trace_path.is_some(), "output_mode_ready");
                display_power.resume().context("Reacquire native display and input")?;
                capture_resume_stage(&mut resume_stages, trace_path.is_some(), "display_resumed");
                power_control.suspended.set(false);
                let restored = application.as_ref().map(|app| app.borrow_mut().resume()).transpose();
                capture_resume_stage(&mut resume_stages, trace_path.is_some(), "application_work_done");
                ui.global::<ShellModel>().set_suspended(false);
                power_wake.request();
                if let Err(error) = &restored { eprintln!("bilicomics: resume preparation failed: {error:#}"); }
                if restored.is_ok() { PowerAck::saved() } else { PowerAck::checkpoint_error() }
            }
            PowerEvent::Quit => {
                sleep_cover.cancel();
                if let Some(app) = &application { app.borrow_mut().hide_sleep_screen(); }
                power_control.quitting.set(true);
                if let Some(app) = &application { app.borrow_mut().request_quit(); }
                let _ = slint::quit_event_loop();
                PowerAck::saved()
            }
        };
        if let Some(path) = trace_path.as_deref() {
            let snapshot = application.as_ref().and_then(|app| app.borrow().reader_lifecycle_snapshot());
            if let Err(error) = append_power_trace(path, event, acknowledgement, &ui, snapshot,
                power_control.native_epdc_mode.get(), &resume_stages) {
                eprintln!("bilicomics: power trace could not be saved: {error:#}");
            }
        }
        Ok(acknowledgement)
    })?;
    if signals.quit_requested() || control.quitting.get() {
        return Ok(());
    }

    let runtime_setup = startup_profile::span("runtime_setup");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("bilicomics-network")
        .enable_all()
        .build()
        .context("Create background workers")?;
    startup_profile::finish(runtime_setup, "ok");
    let handle = runtime.handle().clone();
    let options = AppOptions {
        data_dir,
        profile: arguments.device,
        demo: arguments.demo,
        offline: arguments.offline,
        initial_screen: arguments.screen.clone(),
        landscape: arguments.landscape,
    };
    let mut actions = match arguments.actions.as_deref() {
        Some(path) => serde_json::from_slice::<Vec<ScriptAction>>(&fs::read(path)?)?,
        None => Vec::new(),
    };
    actions.sort_by_key(|action| action.at_ms);
    let deadline = arguments.exit_after_ms.or_else(|| {
        if arguments.actions.is_some() {
            Some(
                actions
                    .last()
                    .map_or(500, |action| action.at_ms.saturating_add(1000)),
            )
        } else if arguments.capture.is_some() {
            Some(1500)
        } else {
            None
        }
    });
    let failures = Rc::new(RefCell::new(Vec::<String>::new()));
    let cancelled = Arc::new(AtomicBool::new(false));
    let cover_gate = CoverPreparationGate::default();
    // Drop before the runtime on every error path, including a failed show().
    let mut startup_lifetime = StartupLifetime::new(cancelled.clone(), cover_gate.clone());
    let close_control = control.clone();
    ui.window().on_close_requested(move || {
        close_control.quitting.set(true);
        if let Some(app) = close_control.application.borrow().as_ref() {
            app.borrow_mut().request_quit();
        }
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::KeepWindowShown
    });

    let (startup_sender, startup_receiver) = mpsc::channel::<StartupEvent>();
    let tick_ui = ui.as_weak();
    let tick_control = control.clone();
    let tick_failures = failures.clone();
    let tick_cancelled = cancelled.clone();
    let tick_platform = platform.clone();
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    let tick_shelf_scene = shared_shelf_scene.clone();
    let startup_capture = arguments.capture_startup.clone();
    let startup_delay = arguments.startup_delay_ms.unwrap_or_default();
    let startup_trace = arguments.lifecycle_trace.clone();
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    let tick_handoff = handoff.clone();
    let overlap_startup_preparation = if arguments.serial_startup_preparation {
        false
    } else {
        #[cfg(all(feature = "kindle", target_os = "linux"))]
        { native_backend.is_some() }
        #[cfg(not(all(feature = "kindle", target_os = "linux")))]
        { false }
    };
    let direct_demo_shelf = overlap_startup_preparation && early_direct_shelf_demo;
    let primary_fonts_only = overlap_startup_preparation
        && (!arguments.demo || direct_demo_shelf)
        && arguments.capture_startup.is_none();
    let startup_workers = StartupWorkers {
        admission: StartupAdmission::new(cancelled.clone()),
        handle: handle.clone(),
        options,
        native: platform.is_kindle,
        delay_ms: startup_delay,
        cancelled: cancelled.clone(),
        sender: startup_sender,
        wake: wake.clone(),
        trace_path: startup_trace.clone(),
        covers: overlap_startup_preparation.then(|| cover_gate.clone()),
        primary_fonts_only,
        direct_demo_shelf,
    };
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    if native_backend.is_some() {
        let retire_signal = first_frame_signal.clone();
        startup_lifetime.set_retirement(move || retire_signal.retire());
        if overlap_startup_preparation {
            let (first_frame_sender, first_frame_receiver) = mpsc::channel();
            first_frame_signal.arm(first_frame_sender)
                .context("Arm background preparation after the first native full SEND")?;
            startup_workers.wait_for_initial_send(&mut startup_lifetime, first_frame_receiver)
                .context("Start the cancelable first-frame receiver")?;
            // Ordinary native launches overlap pure background font mapping and
            // SQLite metadata preparation with initial framebuffer setup and the
            // loading frame; the UI still yields until the loading frame renders.
            if (!arguments.demo || direct_demo_shelf) && arguments.capture_startup.is_none() {
                startup_workers.start();
            }
        }
    }
    let trace_demo_ui = arguments.demo;
    let automatic_error_exit = arguments.capture.is_some()
        || arguments.actions.is_some()
        || arguments.exit_after_ms.is_some();
    let first_rendered = Arc::new(AtomicBool::new(false));
    let render_gate = first_rendered.clone();
    let render_wake = wake.clone();
    let render_trace = arguments.lifecycle_trace.clone();
    let rendering_notifier = ui.window().set_rendering_notifier(move |state, _| {
        if matches!(state, slint::RenderingState::AfterRendering)
            && !render_gate.swap(true, Ordering::AcqRel)
        {
            record_startup_stage(render_trace.as_deref(), "first_scene_rendered", trace_moment(), None);
            render_wake.request();
        }
    }).is_ok();
    // Software renderers may not expose a notifier. In that case the first
    // maintenance turn retains the existing startup yield before consuming work.
    let timer = slint::Timer::default();
    let tick_wake = wake.clone();
    let startup_continue = StartupContinuation::new(wake.clone());
    let mut startup_ui_turn = StartupUiTurn::new(cover_gate);
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    let mut shelf_startup = false;
    let mut fonts = if primary_fonts_only { Fonts::primary_only() } else { Fonts::default() };
    let mut prepared = None::<PreparedApp>;
    let mut fonts_registered = false;
    let mut deferred_full_fonts = false;
    let mut fallback_font_worker_started = !primary_fonts_only;
    let fallback_font_handle = handle.clone();
    let fallback_font_cancelled = cancelled.clone();
    let fallback_font_sender = startup_workers.sender.clone();
    let fallback_font_wake = wake.clone();
    let fallback_font_trace = startup_trace.is_some();
    let mut ready_at = None::<Instant>;
    let mut failed_at = None::<Instant>;
    let mut next_action = 0;
    let mut frame = 0;
    let mut last_animation = Instant::now();
    let mut captured_startup = 0;
    let mut last_reader_trace = String::new();
    let mut last_reader_generation = None::<u64>;
    let mut last_ui_trace = String::new();
    let mut last_checkpoint_trace = None::<serde_json::Value>;
    let mut performance_first_driver = true;
    let mut performance_gate = None::<&'static str>;

    // Direct-Shelf fast path: on ordinary native Kindle launches, background
    // primary-font mmap and SQLite metadata preparation are already running.
    // Wait up to 350 ms (strictly below one wasted loading-screen GC16 refresh
    // cycle) before showing the window; if both finish and the launch targets
    // Shelf, attach and commit Shelf immediately so the very first frame drawn
    // is the real Shelf (skipping the loading screen draw and its EPDC wait).
    // Any slower startup still falls through to the visible loading screen.
    if overlap_startup_preparation
        && (!arguments.demo || direct_demo_shelf)
        && arguments.capture_startup.is_none()
        && startup_delay == 0
        && arguments.prepared_handoff_trace.is_none()
    {
        const DIRECT_SHELF_WAIT_BUDGET: Duration = Duration::from_millis(350);
        let direct_deadline = Instant::now() + DIRECT_SHELF_WAIT_BUDGET;
        let accept_direct_font = |value: PreparedFont,
                                      moment: TraceMoment,
                                      fonts: &mut Fonts,
                                      fonts_registered: &mut bool,
                                      failed_at: &mut Option<Instant>| {
            if let Err(error) = fonts.accept(value) {
                failures.borrow_mut().push(format!("Prepare fonts failed: {error:#}"));
                ui.global::<ShellModel>().set_startup_error(true);
                *failed_at = Some(Instant::now());
                return;
            }
            record_startup_stage(startup_trace.as_deref(), "font_decoded", moment, None);
            while !*fonts_registered && fonts.can_register_next() && failed_at.is_none() {
                let phase = startup_profile::span("font_registration");
                let registration = fonts.register_next();
                startup_profile::finish(phase, if registration.is_ok() { "ok" } else { "error" });
                match registration {
                    Ok(done) => {
                        *fonts_registered = done;
                        record_startup_stage(startup_trace.as_deref(), "font_registered",
                            trace_moment(), Some(fonts.registered_count()));
                        if done {
                            let phase = startup_profile::span("font_finish");
                            let finished = fonts.finish(&ui);
                            startup_profile::finish(phase, if finished.is_ok() { "ok" } else { "error" });
                            if let Err(error) = finished {
                                failures.borrow_mut().push(format!("Register fonts failed: {error:#}"));
                                ui.global::<ShellModel>().set_startup_error(true);
                                *failed_at = Some(Instant::now());
                            }
                        }
                    }
                    Err(error) => {
                        failures.borrow_mut().push(format!("Register fonts failed: {error:#}"));
                        ui.global::<ShellModel>().set_startup_error(true);
                        *failed_at = Some(Instant::now());
                    }
                }
            }
        };
        while failed_at.is_none() && (prepared.is_none() || (!primary_fonts_only && !fonts_registered)) {
            let Some(remaining) = direct_deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match startup_receiver.recv_timeout(remaining) {
                Ok(StartupEvent::Font(value, moment)) => {
                    accept_direct_font(value, moment, &mut fonts, &mut fonts_registered, &mut failed_at);
                }
                Ok(StartupEvent::State(value, moment)) => {
                    startup_profile::mark("state_received");
                    prepared = Some(value);
                    record_startup_stage(startup_trace.as_deref(), "state_prepared", moment, None);
                }
                Ok(StartupEvent::Stage(stage, moment)) => {
                    record_startup_stage(startup_trace.as_deref(), stage, moment, None);
                }
                Ok(StartupEvent::SkipDirectShelf) => {
                    if primary_fonts_only && !fonts_registered && !fallback_font_worker_started {
                        fallback_font_worker_started = true;
                        start_startup_font_worker(
                            &fallback_font_handle,
                            fallback_font_cancelled.clone(),
                            fallback_font_sender.clone(),
                            fallback_font_wake.clone(),
                            fallback_font_trace,
                            true,
                        );
                    }
                    break;
                }
                Ok(StartupEvent::Failed(error)) => {
                    cancelled.store(true, Ordering::Release);
                    prepared = None;
                    fonts = Fonts::default();
                    failures.borrow_mut().push(format!("Application preparation failed: {error}"));
                    ui.global::<ShellModel>().set_startup_error(true);
                    failed_at = Some(Instant::now());
                    break;
                }
                Err(_) => break,
            }
        }
        let mut wait_fallback_fonts = false;
        if failed_at.is_none()
            && primary_fonts_only
            && !fonts_registered
            && let Some(ref prepared_app) = prepared
        {
            let (regular_texts, bold_texts) = prepared_app.shelf_visible_texts();
            let starts_on_shelf = prepared_app.starts_on_shelf();
            if starts_on_shelf
                && Fonts::startup_subsets_cover_texts(regular_texts, bold_texts)
            {
                let phase = startup_profile::span("font_startup_subsets");
                let registered = Fonts::register_startup_subsets(&ui);
                startup_profile::finish(phase, if registered.is_ok() { "ok" } else { "error" });
                match registered {
                    Ok(()) => {
                        fonts_registered = true;
                        deferred_full_fonts = true;
                    }
                    Err(error) => {
                        failures.borrow_mut().push(format!("Register startup subset fonts failed: {error:#}"));
                        ui.global::<ShellModel>().set_startup_error(true);
                        failed_at = Some(Instant::now());
                    }
                }
            } else if !fallback_font_worker_started {
                fallback_font_worker_started = true;
                start_startup_font_worker(
                    &fallback_font_handle,
                    fallback_font_cancelled.clone(),
                    fallback_font_sender.clone(),
                    fallback_font_wake.clone(),
                    fallback_font_trace,
                    true,
                );
                wait_fallback_fonts = starts_on_shelf;
            }
        }
        // Keep waiting inside the remaining Direct-Shelf budget so mapping the
        // 3 primary Noto faces (~25-60 ms) still avoids drawing a wasted ~310 ms
        // GC16 loading screen when shelf titles contain non-subset characters.
        if wait_fallback_fonts {
            while failed_at.is_none() && !fonts_registered {
                let Some(remaining) = direct_deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match startup_receiver.recv_timeout(remaining) {
                    Ok(StartupEvent::Font(value, moment)) => {
                        accept_direct_font(value, moment, &mut fonts, &mut fonts_registered, &mut failed_at);
                    }
                    Ok(StartupEvent::Stage(stage, moment)) => {
                        record_startup_stage(startup_trace.as_deref(), stage, moment, None);
                    }
                    Ok(StartupEvent::Failed(error)) => {
                        cancelled.store(true, Ordering::Release);
                        prepared = None;
                        fonts = Fonts::default();
                        failures.borrow_mut().push(format!("Application preparation failed: {error}"));
                        ui.global::<ShellModel>().set_startup_error(true);
                        failed_at = Some(Instant::now());
                        break;
                    }
                    Ok(StartupEvent::State(..) | StartupEvent::SkipDirectShelf) => {}
                    Err(_) => break,
                }
            }
        }
        if failed_at.is_none()
            && fonts_registered
            && prepared.as_ref().is_some_and(PreparedApp::starts_on_shelf)
        {
            if let Some(prepared_app) = prepared.take() {
                let phase = startup_profile::span("app_attach");
                let attachment = App::attach_prepared(&ui, prepared_app, platform.clone(), handle.clone());
                startup_profile::finish(phase, if attachment.is_ok() { "ok" } else { "error" });
                match attachment {
                    Ok(application) => {
                        let job_wake = wake.clone();
                        application.borrow().set_runtime_wakeup(Arc::new(move || job_wake.request()));
                        *control.application.borrow_mut() = Some(application.clone());
                        startup_profile::mark("app_attached");
                        record_startup_stage(startup_trace.as_deref(), "application_attached", trace_moment(), None);
                        match application.borrow_mut().advance_startup_to_completion() {
                            Ok(true) => {
                                ui.global::<ShellModel>().set_booting(false);
                                #[cfg(all(feature = "kindle", target_os = "linux"))]
                                shared_shelf_scene.set(App::shelf_render_scene(&ui));
                                startup_ui_turn.yield_now();
                                #[cfg(all(feature = "kindle", target_os = "linux"))]
                                { shelf_startup = true; }
                                startup_profile::mark("ui_ready");
                                bilicomics::performance::startup("ui_ready", &serde_json::json!({"direct_shelf": true}));
                                ready_at = Some(Instant::now());
                                bilicomics::log_sinks::restore_normal_priority();
                                let _ = platform.request_refresh(RefreshReason::EnterScreen);
                                if deferred_full_fonts {
                                    deferred_full_fonts = false;
                                    schedule_deferred_full_fonts(&handle, ui.as_weak());
                                }
                                handle.spawn(async {
                                    // Record Frame #1 cold residency BEFORE deferred full-Noto loading runs.
                                    tokio::time::sleep(Duration::from_millis(150)).await;
                                    bilicomics::app_cache::record_hot_pages_async();
                                });
                            }
                            Ok(false) => {}
                            Err(error) => {
                                failures.borrow_mut().push(format!("Initialize application views failed: {error:#}"));
                                ui.global::<ShellModel>().set_startup_error(true);
                                failed_at = Some(Instant::now());
                            }
                        }
                    }
                    Err(error) => {
                        failures.borrow_mut().push(format!("Attach application failed: {error:#}"));
                        ui.global::<ShellModel>().set_startup_error(true);
                        failed_at = Some(Instant::now());
                    }
                }
            }
        }
    }

    #[cfg(all(feature = "kindle", target_os = "linux"))]
    if let Some(backend) = native_backend.as_ref()
        && !arguments.demo
        && arguments.capture_startup.is_none()
        && ui.global::<ShellModel>().get_booting()
    {
        backend.lifecycle_handle().enable_fast_initial_startup_du();
    }

    let driver = Rc::new(RefCell::new(move |source: &'static str| {
            // A pending cover must reach its checked full-frame completion
            // before the suspended gate skips ordinary application work.
            SignalBridge::poll_pending();
            if performance_first_driver {
                performance_first_driver = false;
                if bilicomics::performance::enabled() {
                    bilicomics::performance::startup("driver_first_entry", &serde_json::json!({
                        "source": source, "render_notifier_registered": rendering_notifier,
                        "first_scene_rendered": first_rendered.load(Ordering::Acquire),
                    }));
                }
            }
            let Some(ui) = tick_ui.upgrade() else {
                return;
            };
            let application_quit = tick_control
                .application
                .borrow()
                .as_ref()
                .is_some_and(|app| app.borrow().is_quitting());
            if tick_control.quitting.get() || application_quit {
                let _ = slint::quit_event_loop();
                return;
            }
            if tick_control.suspended.get() {
                return;
            }
            let shell = ui.global::<ShellModel>();
            if shell.get_booting() {
                if failed_at.is_some() {
                    if automatic_error_exit
                        && failed_at.is_some_and(|at| at.elapsed() >= Duration::from_millis(700))
                    {
                        tick_control.quitting.set(true);
                        let _ = slint::quit_event_loop();
                    }
                    return;
                }
                if let Some(path) = startup_capture.as_deref() {
                    if captured_startup == 0 || captured_startup == 1 && frame != 0 {
                        let output = startup_frame_path(path, captured_startup);
                        if let Err(error) = capture_startup_frame(
                            &ui,
                            &output,
                            startup_workers.admission.started(),
                            tick_control.native_epdc_mode.get(),
                        ) {
                            tick_failures
                                .borrow_mut()
                                .push(format!("Startup capture failed: {error:#}"));
                        }
                        captured_startup += 1;
                    }
                }
                if !startup_ui_turn.has_yielded() {
                    if rendering_notifier && !first_rendered.load(Ordering::Acquire) {
                        record_performance_gate(&mut performance_gate, "first_scene");
                        return;
                    }
                    record_performance_gate(&mut performance_gate, "prepare");
                    let admitted = startup_workers.start();
                    startup_ui_turn.yield_now();
                    // Start the 400 ms activity interval after the first loading frame
                    // has been presented so normal startup does not immediately draw a
                    // redundant second loading frame while prepared state is arriving.
                    last_animation = Instant::now();
                    startup_profile::mark("cover_gate_open");
                    if bilicomics::performance::enabled() {
                        bilicomics::performance::startup("ui_worker_gate", &serde_json::json!({
                            "source": source, "workers_admitted_by_ui": admitted,
                            "render_notifier_registered": rendering_notifier,
                            "first_scene_rendered": first_rendered.load(Ordering::Acquire),
                        }));
                    }
                    // Yield this bootstrap turn before consuming even a very fast result,
                    // and schedule an immediate follow-up turn in case workers already
                    // published before this yield.
                    startup_continue.schedule();
                    return;
                }
                while let Ok(event) = startup_receiver.try_recv() {
                    match event {
                        StartupEvent::Font(value, moment) => {
                            if let Err(error) = fonts.accept(value) {
                                tick_failures.borrow_mut().push(format!("Prepare fonts failed: {error:#}"));
                                shell.set_startup_error(true);
                                failed_at = Some(Instant::now());
                                return;
                            }
                            record_startup_stage(startup_trace.as_deref(), "font_decoded", moment, None);
                        }
                        StartupEvent::State(value, moment) => {
                            startup_profile::mark("state_received");
                            #[cfg(all(feature = "kindle", target_os = "linux"))]
                            if let Some(handoff) = tick_handoff.as_ref() {
                                handoff.observe(moment.monotonic_ns, source, runtime_wakeup::monotonic_ns);
                            }
                            prepared = Some(value);
                            record_startup_stage(startup_trace.as_deref(), "state_prepared", moment, None);
                        }
                        StartupEvent::Stage(stage, moment) => {
                            record_startup_stage(startup_trace.as_deref(), stage, moment, None);
                        }
                        StartupEvent::SkipDirectShelf => {}
                        StartupEvent::Failed(error) => {
                            tick_cancelled.store(true, Ordering::Release);
                            prepared = None;
                            fonts = Fonts::default();
                            for pending in startup_receiver.try_iter() { drop(pending); }
                            tick_failures
                                .borrow_mut()
                                .push(format!("Application preparation failed: {error}"));
                            shell.set_startup_error(true);
                            failed_at = Some(Instant::now());
                            return;
                        }
                    }
                }
                if !fonts_registered && primary_fonts_only && let Some(ref prepared_app) = prepared {
                    let (regular_texts, bold_texts) = prepared_app.shelf_visible_texts();
                    if prepared_app.starts_on_shelf()
                        && Fonts::startup_subsets_cover_texts(regular_texts, bold_texts)
                    {
                        let phase = startup_profile::span("font_startup_subsets");
                        let registered = Fonts::register_startup_subsets(&ui);
                        startup_profile::finish(phase, if registered.is_ok() { "ok" } else { "error" });
                        match registered {
                            Ok(()) => {
                                fonts_registered = true;
                                deferred_full_fonts = true;
                            }
                            Err(error) => {
                                tick_failures
                                    .borrow_mut()
                                    .push(format!("Register startup subset fonts failed: {error:#}"));
                                shell.set_startup_error(true);
                                failed_at = Some(Instant::now());
                                return;
                            }
                        }
                    } else if !fallback_font_worker_started {
                        fallback_font_worker_started = true;
                        start_startup_font_worker(
                            &fallback_font_handle,
                            fallback_font_cancelled.clone(),
                            fallback_font_sender.clone(),
                            fallback_font_wake.clone(),
                            fallback_font_trace,
                            true,
                        );
                    }
                }
                if !fonts_registered {
                    record_performance_gate(&mut performance_gate, "fonts");
                    while !fonts_registered && fonts.can_register_next() && failed_at.is_none() {
                        let measured = bilicomics::performance::enabled().then(bilicomics::performance::Span::start);
                        let phase = startup_profile::span("font_registration");
                        let registration = fonts.register_next();
                        startup_profile::finish(phase, if registration.is_ok() { "ok" } else { "error" });
                        if let Some(measured) = measured {
                            bilicomics::performance::startup("font_registration", &serde_json::json!({
                                "elapsed": measured.finish(), "success": registration.is_ok(),
                                "registered_faces": fonts.registered_count(),
                            }));
                        }
                        match registration {
                            Ok(done) => {
                                fonts_registered = done;
                                record_startup_stage(startup_trace.as_deref(), "font_registered",
                                    trace_moment(), Some(fonts.registered_count()));
                                if done {
                                    let measured = bilicomics::performance::enabled().then(bilicomics::performance::Span::start);
                                    let phase = startup_profile::span("font_finish");
                                    let finished = fonts.finish(&ui);
                                    startup_profile::finish(phase, if finished.is_ok() { "ok" } else { "error" });
                                    if let Some(measured) = measured {
                                        bilicomics::performance::startup("font_finish", &serde_json::json!({
                                            "elapsed": measured.finish(), "success": finished.is_ok(),
                                        }));
                                    }
                                    if let Err(error) = finished {
                                        tick_failures
                                            .borrow_mut()
                                            .push(format!("Register fonts failed: {error:#}"));
                                        shell.set_startup_error(true);
                                        failed_at = Some(Instant::now());
                                    }
                                }
                            }
                            Err(error) => {
                                tick_failures
                                    .borrow_mut()
                                    .push(format!("Register fonts failed: {error:#}"));
                                shell.set_startup_error(true);
                                failed_at = Some(Instant::now());
                            }
                        }
                    }
                    if failed_at.is_some() { return; }
                    if !fonts_registered {
                        update_startup_activity(&ui, &tick_platform, &mut frame, &mut last_animation);
                        // A pending prepared face will notify this driver.
                        return;
                    }
                }
                if tick_control.application.borrow().is_none() {
                    record_performance_gate(&mut performance_gate, "state");
                    if fonts_registered {
                        if let Some(prepared) = prepared.take() {
                            if startup_capture.is_some() {
                                shell.set_startup_phase("attach".into());
                            }
                            let phase = startup_profile::span("app_attach");
                            let attachment = App::attach_prepared(&ui, prepared, tick_platform.clone(), handle.clone());
                            startup_profile::finish(phase, if attachment.is_ok() { "ok" } else { "error" });
                            match attachment {
                                Ok(application) => {
                                    #[cfg(all(feature = "kindle", target_os = "linux"))]
                                    { shelf_startup = application.borrow().starts_on_shelf(); }
                                    let job_wake = tick_wake.clone();
                                    application.borrow().set_runtime_wakeup(Arc::new(move || job_wake.request()));
                                    *tick_control.application.borrow_mut() = Some(application);
                                    startup_profile::mark("app_attached");
                                    record_startup_stage(startup_trace.as_deref(), "application_attached", trace_moment(), None);
                                    if startup_capture.is_some() {
                                        startup_continue.schedule();
                                        return;
                                    }
                                }
                                Err(error) => {
                                    tick_failures
                                        .borrow_mut()
                                        .push(format!("Attach application failed: {error:#}"));
                                    shell.set_startup_error(true);
                                    failed_at = Some(Instant::now());
                                    return;
                                }
                            }
                        } else {
                            if shell.get_startup_phase() != "state" {
                                shell.set_startup_phase("state".into());
                            }
                            update_startup_activity(&ui, &tick_platform, &mut frame, &mut last_animation);
                            return;
                        }
                    } else {
                        return;
                    }
                }
                let application = tick_control
                    .application
                    .borrow()
                    .clone()
                    .expect("Attached startup application");
                record_performance_gate(&mut performance_gate, "attach");
                let startup_result = if startup_capture.is_some() {
                    application.borrow_mut().advance_startup()
                } else {
                    application.borrow_mut().advance_startup_to_completion()
                };
                match startup_result {
                    Ok(true) => {
                        shell.set_booting(false);
                        #[cfg(all(feature = "kindle", target_os = "linux"))]
                        tick_shelf_scene.set(App::shelf_render_scene(&ui));
                        startup_profile::mark("ui_ready");
                        record_performance_gate(&mut performance_gate, "ready");
                        bilicomics::performance::startup("ui_ready", &());
                        ready_at = Some(Instant::now());
                        bilicomics::log_sinks::restore_normal_priority();
                        if deferred_full_fonts {
                            deferred_full_fonts = false;
                            schedule_deferred_full_fonts(&handle, ui.as_weak());
                        }
                        handle.spawn(async {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                            bilicomics::app_cache::record_hot_pages_async();
                        });
                        let _ = tick_platform.request_refresh(RefreshReason::EnterScreen);
                        #[cfg(all(feature = "kindle", target_os = "linux"))]
                        if let Some(backend) = native_backend.as_ref()
                            && shelf_startup && App::plain_shelf_is_visible(&ui)
                            && !arguments.serial_shelf_render
                        {
                            let plain_shelf_visible = Arc::new(AtomicBool::new(App::plain_shelf_is_visible(&ui)));
                            backend.lifecycle_handle().allow_initial_render_ahead_if(move ||
                                plain_shelf_visible.load(Ordering::Acquire));
                        }
                        if let Some(path) = startup_trace.as_deref() {
                            if let Err(error) = append_ready_trace(
                                path,
                                "ready",
                                &ui,
                                application.borrow().reader_lifecycle_snapshot(),
                                application.borrow().resource_snapshot(),
                                tick_control.native_epdc_mode.get(),
                            ) {
                                eprintln!(
                                    "bilicomics: startup trace could not be saved: {error:#}"
                                );
                            }
                        }
                        // Results may have queued while startup owned the UI.
                        startup_continue.schedule();
                    }
                    Ok(false) => {
                        record_startup_stage(startup_trace.as_deref(), "attach_stage_advanced", trace_moment(), None);
                        startup_continue.schedule();
                    }
                    Err(error) => {
                        tick_failures
                            .borrow_mut()
                            .push(format!("Initialize application views failed: {error:#}"));
                        shell.set_startup_error(true);
                        failed_at = Some(Instant::now());
                    }
                }
                return;
            }
            let Some(application) = tick_control.application.borrow().clone() else {
                return;
            };
            let elapsed = ready_at
                .get_or_insert_with(Instant::now)
                .elapsed()
                .as_millis() as u64;
            let mut application = application.borrow_mut();
            while let Some(action) = actions
                .get(next_action)
                .filter(|action| action.at_ms <= elapsed)
            {
                if let Err(error) =
                    application.dispatch(&action.section, &action.action, &action.value)
                {
                    if action.section == "lifecycle" {
                        eprintln!("bilicomics: lifecycle checkpoint warning: {error:#}");
                    } else {
                        tick_failures
                            .borrow_mut()
                            .push(format!("Scripted intent failed: {error:#}"));
                        application.request_quit();
                    }
                }
                next_action += 1;
            }
            if let Err(error) = application.tick() {
                tick_failures
                    .borrow_mut()
                    .push(format!("Application update failed: {error:#}"));
                application.request_quit();
            }
            if let Some(path) = startup_trace.as_deref() {
                let resources = application.resource_snapshot();
                if let Some(checkpoint) = anonymous_checkpoint_state(&resources) {
                    if last_checkpoint_trace.as_ref() != Some(&checkpoint) {
                        if let Err(error) = append_trace_record(path, serde_json::json!({
                            "process_id": std::process::id(), "event": "reader-checkpoint",
                            "checkpoint": &checkpoint,
                        })) {
                            eprintln!("bilicomics: reader checkpoint trace could not be saved: {error:#}");
                        }
                        last_checkpoint_trace = Some(checkpoint);
                    }
                }
                let generation = resources
                    .get("reader_generation")
                    .and_then(serde_json::Value::as_u64);
                if let Some(previous) = last_reader_generation.filter(|_| generation.is_none()) {
                    if let Err(error) = append_reader_closed_trace(
                        path,
                        &ui,
                        previous,
                        &resources,
                        tick_control.native_epdc_mode.get(),
                    ) {
                        eprintln!(
                            "bilicomics: reader resource trace could not be saved: {error:#}"
                        );
                    }
                }
                last_reader_generation = generation;
                if trace_demo_ui {
                    let state = ui_state(&ui);
                    let key = serde_json::to_string(&state).unwrap_or_default();
                    if key != last_ui_trace {
                        if let Err(error) =
                            append_ui_trace(path, state, tick_control.native_epdc_mode.get())
                        {
                            eprintln!(
                                "bilicomics: demonstration UI trace could not be saved: {error:#}"
                            );
                        }
                        last_ui_trace = key;
                    }
                }
                if shell.get_route() == "reader"
                    && !ui.global::<ReaderModel>().get_loading()
                    && (ui.global::<ReaderModel>().get_page().size().width > 0
                        || application.reader_has_presented_page())
                {
                    let state = application.reader_lifecycle_snapshot();
                    let key = serde_json::to_string(&state).unwrap_or_default();
                    if key != last_reader_trace {
                        if let Err(error) = append_ready_trace(
                            path,
                            "reader-ready",
                            &ui,
                            state,
                            resources,
                            tick_control.native_epdc_mode.get(),
                        ) {
                            eprintln!("bilicomics: reader trace could not be saved: {error:#}");
                        }
                        last_reader_trace = key;
                    }
                }
            }
            if deadline.is_some_and(|deadline| elapsed >= deadline) || application.is_quitting() {
                tick_control.quitting.set(true);
                let _ = slint::quit_event_loop();
            }
        }));
    let notified_driver = driver.clone();
    let retry_wake = wake.clone();
    ui.on_runtime_wakeup(move || {
        if let Ok(mut drive) = notified_driver.try_borrow_mut() {
            (*drive)("runtime_wakeup");
        } else {
            retry_wake.request();
        }
    });
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(80), move || {
        if let Ok(mut drive) = driver.try_borrow_mut() {
            (*drive)("maintenance_timer");
        }
    });

    #[cfg(all(feature = "kindle", target_os = "linux"))]
    shared_shelf_scene.set(App::shelf_render_scene(&ui));
    ui.show()?;
    if !arguments.kindle {
        ui.window()
            .set_size(slint::LogicalSize::new(width as f32, height as f32));
        let _ = platform.request_refresh(RefreshReason::EnterScreen);
    }
    let shown = trace_moment();
    startup_profile::mark_at("window_shown", shown.monotonic_ns);
    record_startup_stage(arguments.lifecycle_trace.as_deref(), "window_shown", shown, None);
    let loop_result = slint::run_event_loop();
    wake.stop();
    timer.stop();
    ui.on_runtime_wakeup(|| {});
    control.quitting.set(true);
    signals.retire();
    startup_lifetime.stop();
    let application = control.application.borrow().clone();
    let shutdown = application
        .as_ref()
        .map(|app| app.borrow_mut().shutdown())
        .transpose();
    if let Some(path) = arguments.capture.as_deref() {
        let offline = application
            .as_ref()
            .map_or(arguments.offline, |app| app.borrow().is_offline());
        capture_window(
            &ui,
            path,
            &arguments,
            width,
            height,
            offline,
            control.native_epdc_mode.get(),
        )?;
    }
    ui.hide()?;
    *control.application.borrow_mut() = None;
    runtime.shutdown_timeout(Duration::from_secs(3));
    // Futures that had not observed a response retain their pre-submission
    // journal for reconciliation. Flush any observations made while shutting
    // down once more, after asynchronous execution has been retired.
    let final_receipts = application
        .as_ref()
        .map(|app| app.borrow_mut().flush_observed_receipts())
        .transpose();
    drop(application);
    drop(signals);
    loop_result?;
    shutdown?;
    final_receipts?;
    if !failures.borrow().is_empty() {
        bail!("{}", failures.borrow().join("\n"));
    }
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    if let Some((handoff, path)) = handoff.zip(arguments.prepared_handoff_trace.as_deref())
        && let Err(error) = handoff.write(path)
    {
        eprintln!("bilicomics: prepared handoff diagnostics unavailable: {:?}", error.kind());
    }
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    if let Some(path) = arguments.startup_phases.as_deref() {
        startup_profile::write(path, arguments.shelf_render_trace.as_deref().expect("Shelf trace argument"))?;
    }
    Ok(())
}

/// Keep feedback during resource waits without adding display work to attachment.
fn update_startup_activity(ui: &AppWindow, platform: &Platform, frame: &mut i32, last: &mut Instant) {
    if last.elapsed() < Duration::from_millis(400) { return; }
    *frame = (*frame + 1) % 4;
    ui.global::<ShellModel>().set_startup_frame(*frame);
    *last = Instant::now();
    let _ = platform.request_refresh(RefreshReason::Press);
    bilicomics::performance::startup("startup_activity_pulse", &());
}

fn schedule_deferred_full_fonts(handle: &tokio::runtime::Handle, ui_weak: slint::Weak<AppWindow>) {
    let bg_handle = handle.clone();
    handle.spawn(async move {
        // Let Shelf Frame #1 finish rendering and submit to the EPDC before
        // mapping and registering the 42 MiB external Noto font bundle.
        tokio::time::sleep(Duration::from_millis(350)).await;
        if let Ok(Ok(faces)) = bg_handle.spawn_blocking(Fonts::prepare_all_external_faces).await {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let _ = Fonts::finish_deferred_full_fonts(&ui, faces);
                }
            });
        }
    });
}

fn start_startup_font_worker(
    handle: &tokio::runtime::Handle,
    cancelled: Arc<AtomicBool>,
    sender: mpsc::Sender<StartupEvent>,
    wake: RuntimeWake,
    trace_enabled: bool,
    primary_only: bool,
) {
    let font_sender = sender.clone();
    let font_wake = wake.clone();
    let font_cancelled = cancelled.clone();
    bilicomics::performance::startup("font_worker_queued", &());
    let font_worker = handle.spawn_blocking(move || -> Result<()> {
        bilicomics::performance::startup("font_worker_begin", &());
        let measured = bilicomics::performance::enabled().then(bilicomics::performance::Span::start);
        let phase = startup_profile::span("font_prepare");
        let result = (|| -> Result<()> {
        if trace_enabled {
            publish_startup(&font_sender, &font_wake,
                StartupEvent::Stage("font_prepare_begin", trace_moment()))?;
        }
        let deliver = |face| publish_startup(&font_sender, &font_wake, StartupEvent::Font(face, trace_moment()));
        if primary_only {
            Fonts::prepare_primary_faces(&font_cancelled, deliver)?;
        } else {
            Fonts::prepare_faces(&font_cancelled, deliver)?;
        }
        if trace_enabled && !font_cancelled.load(Ordering::Acquire) {
            publish_startup(&font_sender, &font_wake,
                StartupEvent::Stage("fonts_prepared", trace_moment()))?;
        }
        Ok(())
        })();
        startup_profile::finish(phase, if result.is_ok() { "ok" } else { "error" });
        if let Some(measured) = measured {
            bilicomics::performance::startup("font_worker_end", &serde_json::json!({
                "elapsed": measured.finish(), "success": result.is_ok(),
                "cancelled": font_cancelled.load(Ordering::Acquire),
            }));
        }
        result
    });
    observe_startup_worker(handle, font_worker, sender, wake);
}

fn start_startup_workers(
    handle: &tokio::runtime::Handle,
    options: AppOptions,
    delay_ms: u64,
    cancelled: Arc<AtomicBool>,
    sender: mpsc::Sender<StartupEvent>,
    wake: RuntimeWake,
    trace_enabled: bool,
) {
    start_startup_font_worker(handle, cancelled.clone(), sender.clone(), wake.clone(), trace_enabled, false);
    let state_sender = sender.clone();
    let state_wake = wake.clone();
    bilicomics::performance::startup("state_worker_queued", &());
    let state_worker = handle.spawn_blocking(move || -> Result<()> {
        bilicomics::performance::startup("state_worker_begin", &());
        let measured = bilicomics::performance::enabled().then(bilicomics::performance::Span::start);
        let result = (|| -> Result<()> {
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        if cancelled.load(Ordering::Acquire) { return Ok(()); }
        startup_profile::mark("state_worker_begin");
        if trace_enabled {
            publish_startup(&state_sender, &state_wake,
                StartupEvent::Stage("state_prepare_begin", trace_moment()))?;
        }
        if cancelled.load(Ordering::Acquire) { return Ok(()); }
        let prepared = App::prepare(options)?;
        if cancelled.load(Ordering::Acquire) { return Ok(()); }
        let produced = trace_moment();
        startup_profile::mark_at("state_produced", produced.monotonic_ns);
        publish_startup(&state_sender, &state_wake, StartupEvent::State(prepared, produced))
        })();
        if let Some(measured) = measured {
            bilicomics::performance::startup("state_worker_end", &serde_json::json!({
                "elapsed": measured.finish(), "success": result.is_ok(),
                "cancelled": cancelled.load(Ordering::Acquire),
            }));
        }
        result
    });
    observe_startup_worker(handle, state_worker, sender, wake);
}

fn start_overlapped_startup_workers(
    handle: &tokio::runtime::Handle,
    options: AppOptions,
    native: bool,
    delay_ms: u64,
    cancelled: Arc<AtomicBool>,
    sender: mpsc::Sender<StartupEvent>,
    wake: RuntimeWake,
    trace_enabled: bool,
    covers: CoverPreparationGate,
    primary_fonts_only: bool,
    direct_demo_shelf: bool,
) {
    let is_demo = options.demo;
    // Ordinary native launches use compact `.rodata.startup_hot` subset fonts
    // for Frame #1 and defer the 42 MiB external Noto bundle until after submit.
    if !primary_fonts_only {
        start_startup_font_worker(handle, cancelled.clone(), sender.clone(), wake.clone(), trace_enabled, false);
    }
    let metadata_sender = sender.clone();
    let metadata_wake = wake.clone();
    let metadata_cancelled = cancelled.clone();
    bilicomics::performance::startup("state_worker_queued", &());
    let metadata_worker = handle.spawn_blocking(move || -> Result<Option<PreparedAppMetadata>> {
        bilicomics::performance::startup("state_worker_begin", &());
        let measured = bilicomics::performance::enabled().then(bilicomics::performance::Span::start);
        let result = (|| -> Result<Option<PreparedAppMetadata>> {
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            if metadata_cancelled.load(Ordering::Acquire) { return Ok(None); }
            startup_profile::mark("state_worker_begin");
            if trace_enabled {
                publish_startup(&metadata_sender, &metadata_wake,
                    StartupEvent::Stage("state_prepare_begin", trace_moment()))?;
            }
            let phase = startup_profile::span("metadata");
            let metadata = if native && !options.demo {
                App::prepare_metadata_deferred(options)
            } else {
                App::prepare_metadata(options)
            };
            startup_profile::finish(phase, if metadata.is_ok() { "ok" } else { "error" });
            let metadata = metadata?;
            if metadata_cancelled.load(Ordering::Acquire) { return Ok(None); }
            startup_profile::mark("metadata_ready");
            if trace_enabled {
                publish_startup(&metadata_sender, &metadata_wake,
                    StartupEvent::Stage("state_metadata_prepared", trace_moment()))?;
            }
            Ok(Some(metadata))
        })();
        if let Some(measured) = measured {
            bilicomics::performance::startup("state_worker_end", &serde_json::json!({
                "scope": "metadata", "elapsed": measured.finish(), "success": result.is_ok(),
                "cancelled": metadata_cancelled.load(Ordering::Acquire),
            }));
        }
        result
    });
    let completion_handle = handle.clone();
    let completion_sender = sender.clone();
    let completion_wake = wake.clone();
    let state_worker = handle.spawn(async move {
        let prepared = if !is_demo {
            let metadata = metadata_worker.await;
            if cancelled.load(Ordering::Acquire) { return Ok(()); }
            let Some(metadata) = metadata.context("Startup metadata worker stopped")?? else {
                return Ok(());
            };
            if metadata.starts_on_shelf() {
                // Shelf placeholders qualify for first-frame readiness; cached
                // covers decode asynchronously after render.
                Some(metadata.into_prepared_without_covers())
            } else {
                // Non-shelf launches (onboarding, reader resume, etc.) wait on
                // the UI cover gate; notify the Direct-Shelf loop immediately so
                // it does not stall for the remainder of DIRECT_SHELF_WAIT_BUDGET.
                let _ = publish_startup(&completion_sender, &completion_wake, StartupEvent::SkipDirectShelf);
                let metadata_ready = tokio::spawn(async move { Ok(Some(metadata)) });
                complete_after_cover_admission(&completion_handle, metadata_ready, covers,
                    cancelled.clone(), |metadata| {
                        bilicomics::performance::startup("state_cover_worker_begin", &());
                        let measured = bilicomics::performance::enabled().then(bilicomics::performance::Span::start);
                        let result = metadata.prepare_covers();
                        if let Some(measured) = measured {
                            bilicomics::performance::startup("state_cover_worker_end", &serde_json::json!({
                                "elapsed": measured.finish(), "success": result.is_ok(),
                            }));
                        }
                        result
                    }).await?
            }
        } else if direct_demo_shelf {
            let metadata = metadata_worker.await;
            if cancelled.load(Ordering::Acquire) { return Ok(()); }
            let Some(metadata) = metadata.context("Startup metadata worker stopped")?? else {
                return Ok(());
            };
            if metadata.starts_on_shelf() {
                let prepared = completion_handle.spawn_blocking(move || {
                    bilicomics::performance::startup("state_cover_worker_begin", &());
                    let measured = bilicomics::performance::enabled().then(bilicomics::performance::Span::start);
                    let result = metadata.prepare_covers();
                    if let Some(measured) = measured {
                        bilicomics::performance::startup("state_cover_worker_end", &serde_json::json!({
                            "elapsed": measured.finish(), "success": result.is_ok(),
                        }));
                    }
                    result
                }).await.context("Demo cover preparation worker stopped")??;
                Some(prepared)
            } else {
                let _ = publish_startup(&completion_sender, &completion_wake, StartupEvent::SkipDirectShelf);
                let metadata_ready = tokio::spawn(async move { Ok(Some(metadata)) });
                complete_after_cover_admission(&completion_handle, metadata_ready, covers,
                    cancelled.clone(), |metadata| {
                        bilicomics::performance::startup("state_cover_worker_begin", &());
                        let measured = bilicomics::performance::enabled().then(bilicomics::performance::Span::start);
                        let result = metadata.prepare_covers();
                        if let Some(measured) = measured {
                            bilicomics::performance::startup("state_cover_worker_end", &serde_json::json!({
                                "elapsed": measured.finish(), "success": result.is_ok(),
                            }));
                        }
                        result
                    }).await?
            }
        } else {
            complete_after_cover_admission(&completion_handle, metadata_worker, covers,
                cancelled.clone(), |metadata| {
                    bilicomics::performance::startup("state_cover_worker_begin", &());
                    let measured = bilicomics::performance::enabled().then(bilicomics::performance::Span::start);
                    let result = metadata.prepare_covers();
                    if let Some(measured) = measured {
                        bilicomics::performance::startup("state_cover_worker_end", &serde_json::json!({
                            "elapsed": measured.finish(), "success": result.is_ok(),
                        }));
                    }
                    result
                }).await?
        };
        let Some(prepared) = prepared else { return Ok(()); };
        if cancelled.load(Ordering::Acquire) { return Ok(()); }
        let produced = trace_moment();
        startup_profile::mark_at("state_produced", produced.monotonic_ns);
        publish_startup(&completion_sender, &completion_wake, StartupEvent::State(prepared, produced))
    });
    observe_startup_worker(handle, state_worker, sender, wake);
}

fn publish_startup(sender: &mpsc::Sender<StartupEvent>, wake: &RuntimeWake, event: StartupEvent) -> Result<()> {
    sender.send(event).map_err(|_| anyhow::anyhow!("Startup window closed"))?;
    wake.request();
    Ok(())
}

fn observe_startup_worker(
    handle: &tokio::runtime::Handle,
    worker: tokio::task::JoinHandle<Result<()>>,
    sender: mpsc::Sender<StartupEvent>,
    wake: RuntimeWake,
) {
    handle.spawn(async move {
        let failure = match worker.await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(format!("{error:#}")),
            Err(error) => Some(format!("Startup worker stopped: {error}")),
        };
        if let Some(error) = failure {
            let _ = publish_startup(&sender, &wake, StartupEvent::Failed(error));
        }
    });
}

fn record_performance_gate(current: &mut Option<&'static str>, gate: &'static str) {
    if bilicomics::performance::enabled() && *current != Some(gate) {
        *current = Some(gate);
        bilicomics::performance::startup("startup_gate", &serde_json::json!({"gate": gate}));
    }
}

fn record_startup_stage(path: Option<&Path>, stage: &'static str, moment: TraceMoment, font_count: Option<usize>) {
    if bilicomics::performance::enabled() {
        bilicomics::performance::startup(stage, &serde_json::json!({
            "observed": moment, "registered_fonts": font_count,
        }));
    }
    let Some(path) = path else { return; };
    let record = serde_json::json!({
        "process_id": std::process::id(), "event": "startup-stage", "stage": stage,
        "monotonic_ns": moment.monotonic_ns, "elapsed_ms": moment.elapsed_ms,
        "registered_fonts": font_count,
        "timing_scope": "Application preparation or UI rendering; not physical panel completion"
    });
    if let Err(error) = append_trace_record(path, record) {
        eprintln!("bilicomics: startup timing could not be saved: {error:#}");
    }
}

fn anonymous_checkpoint_state(resources: &serde_json::Value) -> Option<serde_json::Value> {
    let checkpoint = resources.get("reader_checkpoint")?.as_object()?;
    let mut output = serde_json::Map::new();
    for name in ["pending", "in_flight"] {
        if let Some(value) = checkpoint.get(name).and_then(serde_json::Value::as_bool) {
            output.insert(name.into(), value.into());
        }
    }
    for name in ["failed_attempts"] {
        if let Some(value) = checkpoint.get(name).and_then(serde_json::Value::as_u64) {
            output.insert(name.into(), value.into());
        }
    }
    (!output.is_empty()).then_some(serde_json::Value::Object(output))
}

fn append_trace_record(path: &Path, mut record: serde_json::Value) -> Result<()> {
    use std::io::Write;
    static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let moment = trace_moment();
    if let Some(object) = record.as_object_mut() {
        object.entry("monotonic_ns").or_insert_with(|| serde_json::json!(moment.monotonic_ns));
        object.entry("elapsed_ms").or_insert_with(|| serde_json::json!(moment.elapsed_ms));
    }
    let mut encoded = serde_json::to_vec(&record)?;
    encoded.push(b'\n');
    let _writer = WRITER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    fs::OpenOptions::new().append(true).create(true).open(path)?.write_all(&encoded)?;
    Ok(())
}

fn startup_frame_path(path: &Path, index: usize) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{stem}-{index}.png"))
}

fn native_mode_name(mode: Option<NativeOutputMode>) -> Option<&'static str> {
    mode.map(|mode| if mode.inverted() { "Y8INV" } else { "Y8" })
}

fn capture_startup_frame(
    ui: &AppWindow,
    path: &Path,
    worker_started: bool,
    native_mode: Option<NativeOutputMode>,
) -> Result<()> {
    save_png(ui, path)?;
    let shell = ui.global::<ShellModel>();
    fs::write(
        path.with_extension("json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "process_id": std::process::id(), "booting": shell.get_booting(),
            "native_epdc_mode": native_mode_name(native_mode), "pixel_semantics": "Logical Slint snapshot before framebuffer compensation",
            "phase": shell.get_startup_phase().as_str(), "animation_frame": shell.get_startup_frame(),
            "worker_started": worker_started,
            "worker_started_semantics": "A successful shared admission CAS before preparation jobs are queued",
            "error": shell.get_startup_error(), "suspended": shell.get_suspended()
        }))?,
    )?;
    Ok(())
}

fn native_mode_from_inversion(inverted: bool) -> NativeOutputMode {
    if inverted {
        NativeOutputMode::Y8Inv
    } else {
        NativeOutputMode::Y8
    }
}

fn capture_resume_stage(stages: &mut Vec<serde_json::Value>, enabled: bool, stage: &str) {
    if !enabled {
        return;
    }
    let uptime = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|value| value.split_whitespace().next().map(str::to_owned));
    stages.push(serde_json::json!({"stage": stage, "uptime_seconds": uptime}));
}

fn capture_native_portrait_stage(
    stages: &mut Vec<serde_json::Value>,
    enabled: bool,
    holding: NativePortraitDirection,
    scanout: NativePortraitDirection,
    independent_pose: bool,
) {
    if !enabled {
        return;
    }
    capture_resume_stage(stages, true, "portrait_direction_ready");
    let direction_name = |direction| match direction {
        NativePortraitDirection::Up => "U",
        NativePortraitDirection::Down => "D",
    };
    if let Some(record) = stages.last_mut().and_then(serde_json::Value::as_object_mut) {
        record.insert("holding_direction".into(), direction_name(holding).into());
        record.insert("scanout_direction".into(), direction_name(scanout).into());
        record.insert("pose_source".into(), if independent_pose { "evdev-native-portrait" } else { "framebuffer-calibration" }.into());
    }
}

fn append_power_trace(
    path: &Path,
    event: PowerEvent,
    ack: PowerAck,
    ui: &AppWindow,
    reader_state: Option<serde_json::Value>,
    native_mode: Option<NativeOutputMode>,
    resume_stages: &[serde_json::Value],
) -> Result<()> {
    let reader = ui.global::<ReaderModel>();
    let record = serde_json::json!({ "process_id": std::process::id(), "event": match event {
        PowerEvent::Suspend => "suspend", PowerEvent::Resume => "resume", PowerEvent::Quit => "quit" },
        "checkpoint_saved": ack.checkpoint_saved, "route": ui.global::<ShellModel>().get_route().as_str(),
        "native_epdc_mode": native_mode_name(native_mode),
        "resume_stages": resume_stages,
        "page": reader.get_page_index(), "comic_title": reader.get_comic_title().as_str(),
        "episode_title": reader.get_episode_title().as_str(), "mode": reader.get_mode().as_str(),
        "booting": ui.global::<ShellModel>().get_booting(), "suspended": ui.global::<ShellModel>().get_suspended(), "reader_state": reader_state });
    append_trace_record(path, record)
}

fn append_ready_trace(
    path: &Path,
    event: &str,
    ui: &AppWindow,
    reader_state: Option<serde_json::Value>,
    reader_resources: serde_json::Value,
    native_mode: Option<NativeOutputMode>,
) -> Result<()> {
    let reader = ui.global::<ReaderModel>();
    append_trace_record(path, serde_json::json!({
            "process_id": std::process::id(), "event": event,
            "native_epdc_mode": native_mode_name(native_mode),
            "route": ui.global::<ShellModel>().get_route().as_str(),
            "reader_loading": reader.get_loading(),
            "frame_size": [reader.get_page().size().width, reader.get_page().size().height],
            "reader_state": reader_state, "reader_resources": reader_resources
        }))
}

fn append_reader_closed_trace(
    path: &Path,
    ui: &AppWindow,
    generation: u64,
    reader_resources: &serde_json::Value,
    native_mode: Option<NativeOutputMode>,
) -> Result<()> {
    append_trace_record(path, serde_json::json!({
            "process_id": std::process::id(), "event": "reader-closed",
            "native_epdc_mode": native_mode_name(native_mode),
            "reader_generation": generation, "route": ui.global::<ShellModel>().get_route().as_str(),
            "reader_resources": reader_resources
        }))
}

fn save_png(ui: &AppWindow, path: &Path) -> Result<(u32, u32)> {
    if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let snapshot = ui.window().take_snapshot()?;
    image::save_buffer(
        path,
        snapshot.as_bytes(),
        snapshot.width(),
        snapshot.height(),
        image::ColorType::Rgba8,
    )?;
    Ok((snapshot.width(), snapshot.height()))
}

fn ui_state(ui: &AppWindow) -> serde_json::Value {
    let catalog = ui.global::<CatalogModel>();
    let downloads = ui.global::<DownloadModel>();
    let reader = ui.global::<ReaderModel>();
    let shell = ui.global::<ShellModel>();
    let auth = ui.global::<AuthModel>();
    let purchase = ui.global::<PurchaseModel>();
    let candidates = catalog.get_candidates();
    let candidates = (0..candidates.row_count())
        .filter_map(|index| candidates.row_data(index))
        .map(|value| value.to_string())
        .collect::<Vec<_>>();
    let items = downloads.get_items();
    let items = (0..items.row_count()).filter_map(|index| items.row_data(index)).map(|item| serde_json::json!({
        "id": item.id.as_str(), "status": item.status.as_str(), "progress": item.progress,
        "error": item.error, "active": item.active, "has_bar": item.has_bar, "selected": item.selected
    })).collect::<Vec<_>>();
    let chapters = reader.get_chapters();
    let chapter_rows = (0..chapters.row_count()).filter_map(|index| chapters.row_data(index))
        .map(|chapter| serde_json::json!({
            "order": chapter.order.as_str(), "current": chapter.current,
            "read": chapter.read, "readable": chapter.readable, "downloaded": chapter.downloaded,
        })).collect::<Vec<_>>();
    let auth_state = serde_json::json!({
        "step": auth.get_step(), "phase": auth.get_phase().as_str(),
        "net_visible": auth.get_net_visible(), "net_phase": auth.get_net_phase().as_str(),
        "return_route": auth.get_return_route().as_str(),
    });
    let purchase_state = serde_json::json!({
        "phase": purchase.get_phase().as_str(), "selected_range": purchase.get_selected_range().as_str(),
        "payment": purchase.get_payment().as_str(), "included": purchase.get_included().row_count(),
        "sufficient": purchase.get_sufficient(), "can_read": purchase.get_result_can_read(), "back": purchase.get_back_label().as_str(),
    });
    let account_state = serde_json::json!({
            "section": ui.global::<AccountModel>().get_section().as_str(),
            "fit": ui.global::<AccountModel>().get_fit().as_str(),
            "dialog": ui.global::<AccountModel>().get_local_dialog().as_str(),
            "recharge_visible": ui.global::<AccountModel>().get_recharge_visible(),
            "recharge_phase": ui.global::<AccountModel>().get_recharge_phase().as_str(),
            "refresh_mode": ui.global::<AccountModel>().get_refresh_mode().as_str(),
            "refresh_mode_note": ui.global::<AccountModel>().get_refresh_mode_note().as_str(),
            "dither": ui.global::<AccountModel>().get_dither(),
            "dither_method": ui.global::<AccountModel>().get_dither_method().as_str(),
            "dither_note": ui.global::<AccountModel>().get_dither_note().as_str(),
    });
    let catalog_state = serde_json::json!({
            "shelf_view": catalog.get_shelf_view().as_str(), "shelf_menu": catalog.get_shelf_menu_open(),
            "shelf_page": catalog.get_shelf_page(), "shelf_pages": catalog.get_shelf_pages(),
            "query": catalog.get_query().as_str(), "composition": catalog.get_composition().as_str(),
            "keyboard": catalog.get_keyboard_visible(), "candidate_page": catalog.get_candidate_page(),
            "candidate_pages": catalog.get_candidate_pages(), "candidates": candidates,
            "detail_id": catalog.get_detail().id.as_str(), "download_selecting": catalog.get_download_selecting(),
            "episode_page": catalog.get_episode_page(), "episode_pages": catalog.get_episode_pages(),
            "episode_filter": catalog.get_episode_filter().as_str(), "episode_descending": catalog.get_episode_descending(),
            "selection_count": catalog.get_selection_count(),
            "detail_back": catalog.get_detail_back_label().as_str(), "locate_visible": catalog.get_detail_locate_visible(),
            "page_selected": catalog.get_detail_page_selected(), "can_select_page": catalog.get_detail_can_select_page(),
            "shelf_state": catalog.get_shelf_state().as_str(), "shelf_filter": catalog.get_shelf_filter().as_str(),
            "store_page": catalog.get_store_page(), "store_pages": catalog.get_store_pages(), "category_picker": catalog.get_category_picker_open(),
            "search_state": catalog.get_search_state().as_str(), "search_results": catalog.get_search_items().row_count(),
            "search_page": catalog.get_search_page(), "numeric": catalog.get_numeric()
    });
    let download_state = serde_json::json!({
            "status_summary": downloads.get_status_summary().as_str(),
            "summary": downloads.get_summary().as_str(), "selecting": downloads.get_selecting(),
            "all_paused": downloads.get_all_paused(), "has_active": downloads.get_has_active(),
            "sheet_open": downloads.get_sheet_open(), "sheet_id": downloads.get_sheet_id().as_str(),
            "task_primary_action": downloads.get_task_primary_action().as_str(),
            "task_secondary_action": downloads.get_task_secondary_action().as_str(),
            "can_read": downloads.get_can_read(), "selected_count": downloads.get_selected_count(),
            "page": downloads.get_page(), "page_count": downloads.get_page_count(),
            "chapter_page": downloads.get_chapter_page(), "chapter_page_count": downloads.get_chapter_page_count(),
            "items": items
    });
    let reader_state = serde_json::json!({
            "fit": reader.get_fit().as_str(), "direction": reader.get_direction().as_str(),
            "return_label": reader.get_return_label().as_str(), "download_state": reader.get_download_state().as_str(),
            "refresh_mode": reader.get_refresh_mode().as_str(),
            "refresh_mode_note": reader.get_refresh_mode_note().as_str(),
            "presented_fast_mode": reader.get_presented_fast_mode(),
            "presented_cpu_dither": reader.get_presented_cpu_dither(),
            "dither": reader.get_dither(),
            "dither_method": reader.get_dither_method().as_str(),
            "dither_note": reader.get_dither_note().as_str(),
            "chapter_page": reader.get_chapter_page(), "chapter_pages": reader.get_chapter_pages(),
            "chapter_filter": reader.get_chapter_filter().as_str(),
            "chapter_descending": reader.get_chapter_descending(),
            "chapter_capacity": reader.get_chapter_capacity(), "chapter_count": reader.get_chapter_count(),
            "chapter_rows": chapter_rows,
            "page": ui.global::<ReaderModel>().get_page_index(),
            "mode": ui.global::<ReaderModel>().get_mode().as_str(),
            "menu": ui.global::<ReaderModel>().get_menu(),
            "sheet": ui.global::<ReaderModel>().get_sheet().as_str(),
            "loading": ui.global::<ReaderModel>().get_loading(),
            "thumbnails_loading": ui.global::<ReaderModel>().get_thumbnails_loading(),
            "thumbnail_count": ui.global::<ReaderModel>().get_thumbnails().row_count(),
            "panel": ui.global::<ReaderModel>().get_panel_index(),
            "strip_screen": ui.global::<ReaderModel>().get_strip_screen(),
            "transition": reader.get_transition()
    });
    serde_json::json!({
        "route": shell.get_route().as_str(), "toast": shell.get_toast().as_str(),
        "online": shell.get_online(), "download_badge": shell.get_pending(),
        "sleep_cover_visible": ui.global::<SleepScreenModel>().get_active(),
        "account": account_state, "catalog": catalog_state, "downloads": download_state,
        "reader": reader_state, "auth": auth_state, "purchase": purchase_state,
    })
}

fn append_ui_trace(
    path: &Path,
    state: serde_json::Value,
    native_mode: Option<NativeOutputMode>,
) -> Result<()> {
    append_trace_record(path, serde_json::json!({
            "process_id": std::process::id(), "event": "ui-state", "view_model_fixture_only": false,
            "native_epdc_mode": native_mode_name(native_mode),
            "demo": true, "state": state
        }))
}

fn capture_window(
    ui: &AppWindow,
    path: &Path,
    arguments: &Arguments,
    width: u32,
    height: u32,
    offline: bool,
    native_mode: Option<NativeOutputMode>,
) -> Result<()> {
    let snapshot_size = save_png(ui, path)?;
    let shell = ui.global::<ShellModel>();
    fs::write(
        path.with_extension("json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "process_id": std::process::id(),
            "native_epdc_mode": native_mode_name(native_mode), "pixel_semantics": "Logical Slint snapshot before framebuffer compensation",
            "profile": arguments.device.id(),
            "route": if shell.get_booting() { "startup".into() } else { shell.get_route() }.as_str(),
            "backend": if arguments.kindle { "kindle" } else { "desktop-software" },
            "demo": arguments.demo, "offline": offline, "offline_requested": arguments.offline,
            "logical_size": [width, height], "window_size": [ui.window().size().width, ui.window().size().height],
            "snapshot_size": [snapshot_size.0, snapshot_size.1],
            "landscape": arguments.landscape, "suspended": shell.get_suspended(),
            "startup": { "booting": shell.get_booting(), "phase": shell.get_startup_phase().as_str(),
                "frame": shell.get_startup_frame(), "error": shell.get_startup_error() },
            "reader": {
                "page": ui.global::<ReaderModel>().get_page_index(), "pages": ui.global::<ReaderModel>().get_page_count(),
                "comic_title": ui.global::<ReaderModel>().get_comic_title().as_str(), "episode_title": ui.global::<ReaderModel>().get_episode_title().as_str(),
                "mode": ui.global::<ReaderModel>().get_mode().as_str(), "direction": ui.global::<ReaderModel>().get_direction().as_str(),
                "fit": ui.global::<ReaderModel>().get_fit().as_str(),
                "menu": ui.global::<ReaderModel>().get_menu(), "sheet": ui.global::<ReaderModel>().get_sheet().as_str(),
                "loading": ui.global::<ReaderModel>().get_loading(), "transition": ui.global::<ReaderModel>().get_transition(),
                "thumbnails_loading": ui.global::<ReaderModel>().get_thumbnails_loading(),
                "thumbnail_count": ui.global::<ReaderModel>().get_thumbnails().row_count(),
                "panel": ui.global::<ReaderModel>().get_panel_index(), "strip_screen": ui.global::<ReaderModel>().get_strip_screen()
            },
            "catalog": { "shelf_view": ui.global::<CatalogModel>().get_shelf_view().as_str(), "query": ui.global::<CatalogModel>().get_query().as_str(),
                "composition": ui.global::<CatalogModel>().get_composition().as_str(), "keyboard": ui.global::<CatalogModel>().get_keyboard_visible(),
                "selection_count": ui.global::<CatalogModel>().get_selection_count() },
            "account_section": ui.global::<AccountModel>().get_section().as_str(), "download_selection": ui.global::<DownloadModel>().get_selecting(),
            "auth_step": ui.global::<AuthModel>().get_step(), "network_prompt": ui.global::<AuthModel>().get_net_visible(),
            "ui": ui_state(ui)
        }))?,
    )?;
    Ok(())
}

fn default_data_dir() -> Result<PathBuf> {
    if cfg!(target_os = "windows") {
        if let Some(path) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
            return Ok(PathBuf::from(path).join("bilicomics"));
        }
    } else if let Some(path) = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(path).join("bilicomics"));
    } else if let Some(path) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(path).join(".local/share/bilicomics"));
    }
    bail!("No per-user data directory is available; supply --data-dir")
}

#[cfg(test)]
mod trace_tests {
    use super::*;

    #[test]
    fn prepared_handoff_trace_is_native_and_separate_from_other_startup_instrumentation() {
        let path = "bili-shelf-0123456789abcdef0123456789abcdef.prepared-handoff.json";
        assert!(Arguments::try_parse_from(["bilicomics", "--prepared-handoff-trace", path]).is_err());
        assert!(Arguments::try_parse_from(["bilicomics", "--kindle", "--prepared-handoff-trace", path]).is_err());
        for conflict in ["--actions", "--performance-trace", "--lifecycle-trace"] {
            assert!(Arguments::try_parse_from(["bilicomics", "--kindle", "--prepared-handoff-trace", path,
                "--shelf-render-trace", "shelf.jsonl", conflict, "other.jsonl"]).is_err());
        }
        let arguments = Arguments::try_parse_from(["bilicomics", "--kindle", "--demo", "--offline",
            "--prepared-handoff-trace", path, "--shelf-render-trace", "shelf.jsonl"]).unwrap();
        assert_eq!(arguments.prepared_handoff_trace.as_deref(), Some(Path::new(path)));
    }

    #[test]
    fn parse_fast_matches_clap_for_production_launches_and_falls_back_otherwise() {
        for argv in [
            vec!["bilicomics", "--kindle", "--device", "scribe", "--data-dir", "/mnt/us/bilicomics/data"],
            vec!["bilicomics", "--kindle", "--device", "pw6", "--data-dir", "/tmp/d", "--offline"],
            vec!["bilicomics", "--demo", "--offline", "--screen", "shelf", "--landscape"],
        ] {
            let fast = Arguments::try_parse_fast_from(&argv).expect("fast path should match production argv");
            let clap = Arguments::try_parse_from(&argv).expect("clap should parse the same argv");
            assert_eq!(fast.device, clap.device);
            assert_eq!(fast.kindle, clap.kindle);
            assert_eq!(fast.data_dir, clap.data_dir);
            assert_eq!(fast.demo, clap.demo);
            assert_eq!(fast.offline, clap.offline);
            assert_eq!(fast.screen, clap.screen);
            assert_eq!(fast.landscape, clap.landscape);
        }
        // Duplicate flags, unknown flags, help, or diagnostic flags must fall back to clap.
        for fallback in [
            vec!["bilicomics", "--help"],
            vec!["bilicomics", "--kindle", "--kindle"],
            vec!["bilicomics", "--kindle", "--device", "unknown"],
            vec!["bilicomics", "--kindle", "--performance-trace", "/tmp/p.jsonl"],
        ] {
            assert!(Arguments::try_parse_fast_from(&fallback).is_none());
        }
    }

    #[test]
    fn shelf_render_trace_requires_native_display_and_excludes_scripted_or_general_diagnostics() {
        assert!(Arguments::try_parse_from(["bilicomics", "--shelf-render-trace", "shelf.jsonl"]).is_err());
        for conflict in ["--actions", "--performance-trace"] {
            assert!(Arguments::try_parse_from(["bilicomics", "--kindle", "--shelf-render-trace", "shelf.jsonl",
                conflict, "other.jsonl"]).is_err());
        }
        let arguments = Arguments::try_parse_from(["bilicomics", "--kindle", "--demo", "--offline",
            "--shelf-render-trace", "shelf.jsonl"]).unwrap();
        assert_eq!(arguments.shelf_render_trace.as_deref(), Some(Path::new("shelf.jsonl")));
        assert!(!arguments.serial_shelf_render);
    }

    #[cfg(all(feature = "kindle", target_os = "linux"))]
    #[test]
    fn startup_phases_requires_an_ordinary_offline_native_shelf_run() {
        let prefix = ["bilicomics", "--kindle", "--offline", "--shelf-render-trace", "shelf.jsonl", "--startup-phases", "phases.json"];
        let arguments = Arguments::try_parse_from(prefix).unwrap();
        assert_eq!(arguments.startup_phases.as_deref(), Some(Path::new("phases.json")));
        assert!(Arguments::try_parse_from(prefix.into_iter().chain(["--early-startup-covers"])).is_err());
        for omitted in ["--kindle", "--offline"] {
            assert!(Arguments::try_parse_from(prefix.into_iter().filter(|arg| *arg != omitted)).is_err());
        }
        assert!(Arguments::try_parse_from(["bilicomics", "--kindle", "--offline", "--startup-phases", "phases.json"]).is_err());
        for conflict in [&["--demo"][..], &["--screen", "shelf"], &["--lifecycle-trace", "other.jsonl"],
            &["--performance-trace", "other.jsonl"], &["--serial-shelf-render"], &["--capture", "screen.png"]] {
            assert!(Arguments::try_parse_from(prefix.into_iter().chain(conflict.iter().copied())).is_err());
        }
    }

    #[cfg(all(feature = "kindle", target_os = "linux"))]
    #[tokio::test(flavor = "current_thread")]
    async fn native_startup_admits_covers_without_diagnostics_or_an_early_ui_turn() {
        let arguments = Arguments::try_parse_from(["bilicomics", "--kindle", "--device", "scribe"]).unwrap();
        assert!(arguments.startup_phases.is_none());
        assert!(arguments.performance_trace.is_none());
        assert!(arguments.shelf_render_trace.is_none());
        assert!(!arguments.serial_startup_preparation);

        let scratch = tempfile::tempdir().unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let covers = CoverPreparationGate::default();
        let mut ui_turn = StartupUiTurn::new(covers.clone());
        let (sender, receiver) = mpsc::channel();
        let workers = StartupWorkers {
            admission: StartupAdmission::new(cancelled.clone()),
            handle: tokio::runtime::Handle::current(),
            options: AppOptions {
                data_dir: scratch.path().join("data"), profile: arguments.device, demo: false, offline: true,
                initial_screen: String::new(), landscape: false,
            },
            // Simulate JPEG absence without contacting a native device.
            native: false,
            delay_ms: 0,
            cancelled: cancelled.clone(),
            sender,
            wake: RuntimeWake::new(slint::Weak::default()),
            trace_path: None,
            covers: Some(covers.clone()),
            primary_fonts_only: false,
            direct_demo_shelf: false,
        };
        let (notice, first_frame_receiver) = mpsc::channel();
        let mut lifetime = StartupLifetime::new(cancelled, covers.clone());
        workers.wait_for_initial_send(&mut lifetime, first_frame_receiver).unwrap();
        assert!(!workers.admission.started());
        notice.send(bilicomics::performance::native_trace::FirstFrameNotice::default()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match receiver.try_recv() {
                    Ok(StartupEvent::State(..)) => break,
                    Ok(StartupEvent::Failed(error)) => panic!("Prepare isolated startup state: {error}"),
                    Ok(_) | Err(mpsc::TryRecvError::Empty) => tokio::time::sleep(Duration::from_millis(5)).await,
                    Err(mpsc::TryRecvError::Disconnected) => panic!("Startup worker disconnected"),
                }
            }
        }).await.expect("The unprofiled SEND must admit and finish the bounded workers");
        assert!(workers.admission.started());
        assert!(!workers.start());
        assert!(!ui_turn.has_yielded());
        assert!(!covers.release(CoverAdmission::UiTurn));
        ui_turn.yield_now();
        assert!(ui_turn.has_yielded());
    }

    #[test]
    fn serial_shelf_render_requires_native_shelf_diagnostics() {
        assert!(!Arguments::try_parse_from(["bilicomics"]).unwrap().serial_shelf_render);
        for missing in [
            &["bilicomics", "--serial-shelf-render"][..],
            &["bilicomics", "--serial-shelf-render", "--kindle"],
            &["bilicomics", "--serial-shelf-render", "--shelf-render-trace", "shelf.jsonl"],
        ] {
            assert!(Arguments::try_parse_from(missing).is_err());
        }
        let arguments = Arguments::try_parse_from([
            "bilicomics", "--kindle", "--shelf-render-trace", "shelf.jsonl", "--serial-shelf-render",
        ]).unwrap();
        assert!(arguments.serial_shelf_render);
    }

    #[test]
    fn serial_startup_control_requires_both_isolated_fixture_flags() {
        assert!(Arguments::try_parse_from(["bilicomics", "--serial-startup-preparation"]).is_err());
        assert!(Arguments::try_parse_from([
            "bilicomics", "--serial-startup-preparation", "--demo",
        ]).is_err());
        assert!(Arguments::try_parse_from([
            "bilicomics", "--serial-startup-preparation", "--offline",
        ]).is_err());
        let arguments = Arguments::try_parse_from([
            "bilicomics", "--serial-startup-preparation", "--demo", "--offline",
        ]).unwrap();
        assert!(arguments.serial_startup_preparation);
    }

    #[test]
    fn checkpoint_trace_excludes_identity_and_error_payloads() {
        let resources = serde_json::json!({"reader_checkpoint": {
            "pending": true, "in_flight": false, "failed_attempts": 2,
            "account": "private-account", "comic": "private-comic",
            "anchor": {"page_id": "private-page"}, "error": "private-path",
        }});
        assert_eq!(anonymous_checkpoint_state(&resources), Some(serde_json::json!({
            "pending": true, "in_flight": false, "failed_attempts": 2,
        })));
    }

    #[test]
    fn absent_or_malformed_checkpoint_fields_do_not_produce_a_trace_payload() {
        assert_eq!(anonymous_checkpoint_state(&serde_json::json!({})), None);
        assert_eq!(anonymous_checkpoint_state(&serde_json::json!({"reader_checkpoint": {
            "pending": "private-value", "in_flight": {}, "failed_attempts": "private-error",
        }})), None);
    }
}
