use std::cell::RefCell;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::Rgb8Pixel;
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, RenderingRotation, RepaintBufferType,
};
use slint::platform::{Clipboard, EventLoopProxy, Platform, PlatformError, WindowAdapter};

use crate::clipboard::{ClipboardKind, ClipboardStore};
use crate::direct_reader::{DirectReaderFrameHandle, all_binary_bytes};
use crate::dithering::DitheringHandle;
use crate::first_frame_signal::{FirstFrameNotice, FirstFrameSignalHandle};
use crate::lifecycle::DisplayLifecycleHandle;
use crate::performance::{ClockSample, PerformanceSampleKind, PerformanceTraceHandle, Recording, monotonic_ns, observe_rgb_frame};
use crate::power::{arm_wakealarm, find_wakealarm, suspend_to_mem};
use crate::refresh::{PendingRefresh, PhysicalRect, RefreshHandle};
use crate::shelf_render_trace::{ShelfRenderOrder as DrawOrder, covers_window};
use crate::touch::has_accelerometer;
use crate::wakeup::{self, KindleEventLoopProxy, Queue, Wakeup};
use crate::{OnWakeCallback, WakeSchedule};

// Animations get redrawn at most ~30 fps. E-ink can't keep up with anything
// faster, so quicker wakes would just waste battery.
const ANIMATION_FRAME: Duration = Duration::from_millis(33);

pub(crate) struct KindlePlatform {
    pub(crate) window: Rc<MinimalSoftwareWindow>,
    start: Instant,
    queue: Queue,
    wakeup: Wakeup,
    quit_flag: Arc<AtomicBool>,
    pub(crate) wake_schedule: Arc<Mutex<Option<WakeSchedule>>>,
    pub(crate) on_wake: OnWakeCallback,
    black_and_white: Arc<AtomicBool>,
    rotation: Arc<AtomicU32>,
    refresh_pending: Arc<Mutex<PendingRefresh>>,
    dithering: DitheringHandle,
    lifecycle: DisplayLifecycleHandle,
    performance_trace: PerformanceTraceHandle,
    first_frame_signal: FirstFrameSignalHandle,
    direct_reader_frame: DirectReaderFrameHandle,
    clipboard: RefCell<ClipboardStore>,
}

impl KindlePlatform {
    pub(crate) fn new(
        wake_schedule: Arc<Mutex<Option<WakeSchedule>>>,
        on_wake: OnWakeCallback,
        black_and_white: Arc<AtomicBool>,
        rotation: Arc<AtomicU32>,
    ) -> std::io::Result<Self> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        let wakeup = wakeup::make_wakeup()?;
        let quit_flag = Arc::new(AtomicBool::new(false));
        let refresh_pending = Arc::new(Mutex::new(PendingRefresh::default()));
        let dithering = DitheringHandle::native(wakeup.write.clone());
        let lifecycle = DisplayLifecycleHandle::new(
            window.clone(),
            refresh_pending.clone(),
            wakeup.write.clone(),
            quit_flag.clone(),
        );
        Ok(Self {
            window,
            start: Instant::now(),
            queue: wakeup::new_queue(),
            wakeup,
            quit_flag,
            wake_schedule,
            on_wake,
            black_and_white,
            rotation,
            refresh_pending,
            dithering,
            lifecycle,
            performance_trace: PerformanceTraceHandle::default(),
            first_frame_signal: FirstFrameSignalHandle::default(),
            direct_reader_frame: DirectReaderFrameHandle::default(),
            clipboard: RefCell::new(ClipboardStore::default()),
        })
    }

    pub(crate) fn refresh_handle(&self) -> RefreshHandle {
        RefreshHandle {
            pending: self.refresh_pending.clone(),
            wake: self.wakeup.write.clone(),
            quit: self.quit_flag.clone(),
            suspended: self.lifecycle.suspended_flag(),
        }
    }

    pub(crate) fn lifecycle_handle(&self) -> DisplayLifecycleHandle {
        self.lifecycle.clone()
    }

    pub(crate) fn dithering_handle(&self) -> DitheringHandle {
        self.dithering.clone()
    }

    pub(crate) fn performance_trace_handle(&self) -> PerformanceTraceHandle {
        self.performance_trace.clone()
    }

    pub(crate) fn first_frame_signal_handle(&self) -> FirstFrameSignalHandle {
        self.first_frame_signal.clone()
    }

    pub(crate) fn direct_reader_frame_handle(&self) -> DirectReaderFrameHandle {
        self.direct_reader_frame.clone()
    }

    fn begin_frame_trace(&self, framebuffer: &crate::framebuffer::Framebuffer,
        rendered: bool, initial_frame: bool, forced_full: bool,
        rotation_degrees: u32, black_and_white: bool) -> Option<Recording>
    {
        let mut trace = self.performance_trace.begin(PerformanceSampleKind::Frame)?;
        let layout = framebuffer.retained_layout();
        trace.sample.framebuffer_size = Some((layout.width, layout.height));
        trace.sample.framebuffer_stride = Some(layout.stride);
        trace.sample.framebuffer_bits_per_pixel = Some(layout.bits_per_pixel);
        trace.sample.rotation_degrees = Some(rotation_degrees);
        trace.sample.output_inverted = Some(framebuffer.output_inverted());
        trace.sample.black_and_white = Some(black_and_white);
        trace.sample.hardware_y4_requested = Some(self.dithering.requested());
        trace.sample.hardware_y4_available = Some(self.dithering.hardware_y4_available());
        trace.sample.software_dither_fallback = Some(framebuffer.software_dither_active());
        trace.sample.rendered = rendered;
        trace.sample.initial_frame = initial_frame && rendered;
        trace.sample.forced_full = forced_full;
        trace.sample.preceding_update_marker = framebuffer.last_accepted_update_marker();
        trace.sample.completed_update_marker = framebuffer.last_completed_update_marker();
        Some(trace)
    }

    /// Suspend the device to RAM once it's been idle for `stay_awake` with no
    /// pending work, then arm the wakealarm to bring it back. Returns `true`
    /// if a suspend cycle ran (the caller should restart the event loop).
    fn suspend_if_idle(&self, wakealarm: Option<&Path>, last_interaction: &mut Instant) -> bool {
        let (Some(schedule), Some(wakealarm_path)) = (
            *self.wake_schedule.lock().expect("wake schedule poisoned"),
            wakealarm,
        ) else {
            return false;
        };

        // Pending Slint timers don't block suspend: they'll just fire on
        // resume (a 1 Hz clock timer would otherwise pin the device awake).
        let nothing_pending = !self.window.has_active_animations()
            && wakeup::queue_is_empty(&self.queue, &self.quit_flag);
        let nothing_pending = nothing_pending
            && self
                .refresh_pending
                .lock()
                .expect("refresh queue poisoned")
                .is_empty();
        if self.quit_flag.load(Ordering::SeqCst)
            || last_interaction.elapsed() < schedule.stay_awake
            || !nothing_pending
        {
            return false;
        }

        if self
            .lifecycle
            .with_framebuffer(|framebuffer| framebuffer.wait_for_update_complete())
            .is_err()
        {
            return false;
        }

        // If arming fails we still suspend, sleeping to save battery is better than
        // staying awake.
        if let Err(e) = arm_wakealarm(wakealarm_path, schedule.wake_interval) {
            log::error!(
                "failed to arm RTC wakealarm: {e}; device may only wake on user input this cycle"
            );
        }
        if let Err(e) = suspend_to_mem() {
            log::error!("suspend-to-RAM failed: {e}");
        }

        // Start a fresh stay_awake window so the consumer's app
        // gets at least that long to react.
        *last_interaction = Instant::now();
        // Fire the consumer's on-wake callback (if any) before any rendering
        // this cycle, so e.g. an HTTP poll runs before the next draw shows
        // stale data.
        if let Some(callback) = self.on_wake.borrow_mut().as_mut() {
            callback();
        }
        true
    }
}

impl Platform for KindlePlatform {
    fn set_clipboard_text(&self, text: &str, clipboard: Clipboard) {
        let kind = match clipboard {
            Clipboard::DefaultClipboard => ClipboardKind::Default,
            Clipboard::SelectionClipboard => ClipboardKind::Selection,
            _ => return,
        };
        self.clipboard.borrow_mut().set(kind, text);
    }

    fn clipboard_text(&self, clipboard: Clipboard) -> Option<String> {
        let kind = match clipboard {
            Clipboard::DefaultClipboard => ClipboardKind::Default,
            Clipboard::SelectionClipboard => ClipboardKind::Selection,
            _ => return None,
        };
        self.clipboard.borrow().text(kind)
    }

    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(KindleEventLoopProxy {
            queue: self.queue.clone(),
            _read_fd: self.wakeup.read.clone(),
            write_fd: self.wakeup.write.clone(),
            quit_flag: self.quit_flag.clone(),
        }))
    }

    fn run_event_loop(&self) -> Result<(), PlatformError> {
        struct QuitOnExit {
            quit: Arc<AtomicBool>,
            queue: Queue,
            lifecycle: DisplayLifecycleHandle,
            first_frame_signal: FirstFrameSignalHandle,
        }
        impl Drop for QuitOnExit {
            fn drop(&mut self) {
                self.first_frame_signal.retire();
                let pending = wakeup::close_and_take_pending(&self.queue, &self.quit);
                self.lifecycle.release_event_loop_io();
                drop(pending);
            }
        }
        let _quit_on_exit = QuitOnExit {
            quit: self.quit_flag.clone(),
            queue: self.queue.clone(),
            lifecycle: self.lifecycle.clone(),
            first_frame_signal: self.first_frame_signal.clone(),
        };
        // Opening native devices is deferred. An initially sleeping process
        // must not grab touch, fill the framebuffer, or flash the system UI.
        let mut geometry = None;
        let mut gray_frame_buffer: Vec<crate::frame_render::Gray8Pixel> = Vec::new();
        let mut rgb_buffer: Vec<Rgb8Pixel> = Vec::new();
        let mut gray_buffer = Vec::new();
        let mut last_render_was_rgb = false;
        let mut last_render_was_direct_gray = false;
        let mut last_direct_revision: u64 = 0;
        let mut render_offset = 0;
        let mut initial_fill = true;
        let mut applied_rotation = self.rotation.load(Ordering::Relaxed);
        let mut applied_dithering = self.dithering.revision();
        let wakeup_read_fd = self.wakeup.read.as_raw_fd();
        let mut wakealarm = None;
        let mut last_interaction = Instant::now();

        loop {
            if self.quit_flag.load(Ordering::SeqCst) {
                break;
            }
            let mut setup_trace = if geometry.is_none() {
                self.performance_trace.begin(PerformanceSampleKind::InitialSetup)
            } else { None };
            let io_started = setup_trace.as_ref().map(|_| ClockSample::now());
            let active_io = self.lifecycle.ensure_active_io()?;
            if let Some(trace) = setup_trace.as_mut() {
                trace.sample.stages.active_io = io_started.map(ClockSample::finish);
            }
            if let Some(size) = active_io {
                if geometry.is_none() {
                    geometry = Some(size);
                    let buffers_started = setup_trace.as_ref().map(|_| ClockSample::now());
                    gray_frame_buffer = vec![
                        crate::frame_render::Gray8Pixel::default();
                        size.0 as usize * size.1 as usize
                    ];
                    gray_buffer = vec![0u8; size.0 as usize];
                    if let Some(trace) = setup_trace.as_mut() {
                        trace.sample.framebuffer_size = Some(size);
                        trace.sample.stages.buffer_setup = buffers_started.map(ClockSample::finish);
                    }
                    let window_started = setup_trace.as_ref().map(|_| ClockSample::now());
                    render_offset = resolved_render_offset(
                        self.lifecycle.native_render_offset(),
                        launch_render_offset,
                    );
                    crate::touch::set_input_diagnostic_render_offset(render_offset);
                    applied_rotation = self.rotation.load(Ordering::Relaxed);
                    self.window
                        .set_size(rotated_size(size, applied_rotation, render_offset));
                    self.window.request_redraw();
                    wakealarm = find_wakealarm().ok();
                    if let Some(trace) = setup_trace.as_mut() {
                        trace.sample.stages.window_setup = window_started.map(ClockSample::finish);
                    }
                }
                let observer_started = setup_trace.as_ref().map(|_| ClockSample::now());
                self.lifecycle.ensure_portrait_observer()?;
                if let Some(trace) = setup_trace.as_mut() {
                    trace.sample.stages.portrait_observer_setup = observer_started.map(ClockSample::finish);
                }
            }
            if active_io.is_some() {
                if let Some(trace) = setup_trace {
                    trace.finish();
                }
            }
            // External screensaver ownership takes precedence over the
            // optional upstream RTC schedule. It does not program sysfs.
            if !self.lifecycle.is_suspended()
                && !self.lifecycle.needs_full_redraw()
                && self.lifecycle.pending_sleep_presentation()
                    .map_err(|error| PlatformError::Other(error.to_string()))?.is_none()
                && self.suspend_if_idle(wakealarm.as_deref(), &mut last_interaction)
            {
                self.lifecycle.retire_shelf_render_trace();
                continue;
            }
            if self.quit_flag.load(Ordering::SeqCst) {
                break;
            }

            // Sleep and a submitted frame awaiting input synchronization use
            // descriptor wakeups only. Neither state drives Slint timers.
            let timeout_ms: libc::c_int = if self.lifecycle.is_suspended()
                || self.lifecycle.live_input_drain_waiting()
            {
                -1
            } else if self.lifecycle.needs_full_redraw() {
                1
            } else {
                match (
                    self.window.has_active_animations(),
                    slint::platform::duration_until_next_timer_update(),
                ) {
                    (true, Some(d)) => duration_to_ms(d.min(ANIMATION_FRAME)),
                    (true, None) => duration_to_ms(ANIMATION_FRAME),
                    (false, Some(d)) => duration_to_ms(d),
                    (false, None) => -1,
                }
            };

            let (touch_fd, input_generation) = self.lifecycle.touch_poll_snapshot();
            let (portrait_fd, portrait_generation) = self.lifecycle.portrait_poll_snapshot();
            let mut file_descriptors = [
                libc::pollfd {
                    fd: touch_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wakeup_read_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: portrait_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];

            // Block until an fd has activity or the timeout expires.
            // Retry on EINTR, bail on any other error.
            // SAFETY: fds is a valid 3-element array while poll runs.
            let poll_result = unsafe {
                libc::poll(
                    file_descriptors.as_mut_ptr(),
                    file_descriptors.len() as libc::nfds_t,
                    timeout_ms,
                )
            };
            if poll_result < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(PlatformError::Other(format!("poll failed: {err}")));
            }

            let err_bits = libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;
            if file_descriptors[1].revents & err_bits != 0 {
                return Err(PlatformError::Other(format!(
                    "poll: control fd died (revents={:#x})",
                    file_descriptors[1].revents
                )));
            }

            // Empty the pipe before running closures so any new wakeup that arrives
            // while a closure runs still triggers another loop iteration.
            let mut wakeup_ran = false;
            if file_descriptors[1].revents & libc::POLLIN != 0 {
                wakeup::drain(&self.wakeup.read);
                let pending = wakeup::take_pending(&self.queue, &self.quit_flag);
                wakeup_ran = !pending.is_empty();
                for c in pending {
                    if self.quit_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    c();
                }
            }

            // Check early for quit before doing more work
            if self.quit_flag.load(Ordering::SeqCst) {
                break;
            }

            // A control closure may have synchronously dropped/replaced the
            // polled touch fd. Its old revents must not terminate the app or
            // be replayed into the freshly grabbed input lease.
            if self.lifecycle.is_suspended() {
                continue;
            }
            if geometry.is_none() {
                continue;
            }
            // A holding-direction change precedes touch dispatch. Its contact
            // cancellation and full-frame barrier invalidate the old poll snapshot.
            if file_descriptors[2].revents & err_bits != 0 {
                self.lifecycle.retire_portrait_observer(portrait_generation);
            } else if file_descriptors[2].revents & libc::POLLIN != 0 {
                match self.lifecycle.poll_portrait(portrait_generation) {
                    Ok(true) => last_interaction = Instant::now(),
                    Ok(false) => {},
                    Err(error) => {
                        log::warn!("live portrait observation disabled until resume: {error}");
                    }
                }
            }
            if self.lifecycle.is_suspended() || self.quit_flag.load(Ordering::SeqCst) {
                continue;
            }
            if input_generation == self.lifecycle.input_generation()
                && file_descriptors[0].revents & err_bits != 0
            {
                return Err(PlatformError::Other(format!(
                    "poll: touch fd died (revents={:#x})",
                    file_descriptors[0].revents
                )));
            }

            // The full frame was already written and refreshed. Only a fresh
            // touch readiness retries its final drain; never dispatch that
            // same queued contact or repaint while the report is missing.
            // A control/gyro transition above can reset waiting for a new frame.
            let sleep_token = self.lifecycle.pending_sleep_presentation()
                .map_err(|error| PlatformError::Other(error.to_string()))?;
            if self.lifecycle.live_input_drain_waiting() && sleep_token.is_none() {
                if input_generation == self.lifecycle.input_generation()
                    && file_descriptors[0].revents & libc::POLLIN != 0
                {
                    self.lifecycle.complete_full_redraw()?;
                    if !self.lifecycle.live_input_drain_waiting() {
                        last_interaction = Instant::now();
                    }
                }
                continue;
            }

            let force_full = self.lifecycle.needs_full_redraw() || sleep_token.is_some();
            // Nonblocking poll(0) touch priority check: if a finger tap arrived
            // while wakeup closures ran, dispatch it ahead of maintenance timers
            // or queued background repaints.
            let touch_ready = input_generation == self.lifecycle.input_generation()
                && ((file_descriptors[0].revents & libc::POLLIN != 0)
                    || (wakeup_ran && !force_full && fd_readable_nonblocking(touch_fd)));
            if !force_full && touch_ready {
                last_interaction = Instant::now();
            }
            if !force_full {
                if touch_ready {
                    let native_touch_offset = self.lifecycle.native_touch_offset();
                    crate::touch::set_input_diagnostic_native_touch_offset(native_touch_offset);
                    self.lifecycle
                        .poll_touch((applied_rotation + native_touch_offset) % 360);
                    if self.lifecycle.is_suspended() {
                        continue;
                    }
                }
                // If a wakeup closure already queued a frame refresh, submit that
                // ready frame immediately before running maintenance timers; any
                // due timer will fire on the very next poll with timeout 0.
                let defer_timers = wakeup_ran
                    && !self
                        .refresh_pending
                        .lock()
                        .expect("refresh queue poisoned")
                        .is_empty();
                if !defer_timers {
                    slint::platform::update_timers_and_animations();
                    if self.lifecycle.is_suspended() {
                        continue;
                    }
                }
            }

            // A timer or input callback may have changed output polarity. Such
            // a frame must use the same complete rewrite as a control callback.
            let sleep_token = self.lifecycle.pending_sleep_presentation()
                .map_err(|error| PlatformError::Other(error.to_string()))?;
            let force_full = force_full || self.lifecycle.needs_full_redraw() || sleep_token.is_some();
            let black_and_white = self.black_and_white.load(Ordering::Relaxed);
            let dithering_revision = self.dithering.revision();
            let dithering_changed = dithering_revision != applied_dithering;
            let app_rotation = self.rotation.load(Ordering::Relaxed);
            let native_render_offset = self
                .lifecycle
                .native_render_offset()
                .unwrap_or(render_offset);
            let app_rotation_changed = app_rotation != applied_rotation;
            let rotation_changed = app_rotation_changed || native_render_offset != render_offset;
            // Live portrait has already invalidated any pre-change candidate.
            // Its loading-screen redraw is not a new startup or a resume.
            let portrait_repaint_only = self.lifecycle.live_portrait_repaint_pending()
                && !app_rotation_changed
                && sleep_token.is_none();
            if !initial_fill && (force_full || rotation_changed) && !portrait_repaint_only {
                self.lifecycle.retire_shelf_render_trace();
            }
            let (panel_width, panel_height) = geometry.expect("active framebuffer has geometry");
            if rotation_changed {
                applied_rotation = app_rotation;
                render_offset = native_render_offset;
                crate::touch::set_input_diagnostic_render_offset(render_offset);
                self.window.set_size(rotated_size(
                    (panel_width, panel_height),
                    app_rotation,
                    render_offset,
                ));
                self.window.request_redraw();
            }
            // Snapshot before drawing. Requests produced concurrently during
            // this render stay queued for the next awakened iteration.
            let pending = self
                .refresh_pending
                .lock()
                .expect("refresh queue poisoned")
                .take();
            let complete_frame_replacement = pending.requires_complete_frame();
            let use_rgb = self.performance_trace.rgb_fingerprints_enabled();
            let pixel_count = panel_width as usize * panel_height as usize;
            let effective_rotation = (applied_rotation + render_offset) % 360;
            let (direct_revision, direct_candidate) = self.direct_reader_frame.snapshot();
            let direct_gray = direct_candidate.filter(|frame| {
                !use_rgb
                    && !initial_fill
                    && sleep_token.is_none()
                    && !dithering_changed
                    && matches!(effective_rotation, 0 | 180)
                    && frame.width == panel_width
                    && frame.height == panel_height
                    && frame.luma.len() == pixel_count
                    && !self.lifecycle.shelf_render_scene_pending()
            });
            let use_direct_gray = direct_gray.is_some();
            let direct_frame_changed = use_direct_gray && direct_revision != last_direct_revision;
            let left_direct_gray = !initial_fill && !use_direct_gray && last_render_was_direct_gray;
            let buffer_kind_changed = !initial_fill && use_rgb != last_render_was_rgb;
            let full_repaint = rotation_changed || force_full || dithering_changed
                || complete_frame_replacement || buffer_kind_changed;
            let slint_new_buffer = full_repaint || left_direct_gray;
            if !use_direct_gray
                && (!pending.is_empty() || force_full || dithering_changed || buffer_kind_changed
                    || left_direct_gray)
            {
                self.window.request_redraw();
            }
            if use_rgb && rgb_buffer.len() != pixel_count {
                rgb_buffer.resize(pixel_count, Rgb8Pixel::default());
            }
            let mut dirty_region = None;
            let mut did_draw = false;
            let mut initial_draw = false;
            let mut frame_trace = None;
            let mut shelf_sample = None;
            let startup_draw = StartupDraw {
                current: self.lifecycle.take_initial_render_permission(),
                initial: initial_fill,
                lifecycle_forced: force_full,
                rotation_changed,
                dithering_changed,
                hardware_y4: self.dithering.requested(),
                bilevel: black_and_white,
            };
            let frame_result = self.lifecycle.with_framebuffer(|frame_buffer| -> Result<(), PlatformError> {
                frame_buffer.require_known_dithering_delivery()
                    .map_err(|error| PlatformError::Other(format!("display delivery is uncertain; further native writes are blocked: {error}")))?;
                frame_buffer.set_dithering(self.dithering.clone(), black_and_white);
                let mut draw_error = None;
                let mut direct_all_binary: Option<bool> = None;
                if let Some(direct) = direct_gray.as_ref() {
                    if direct_frame_changed || !pending.is_empty() || force_full
                        || rotation_changed || dithering_changed
                    {
                        did_draw = true;
                        frame_trace = self.begin_frame_trace(frame_buffer, false, false,
                            full_repaint, effective_rotation, black_and_white);
                        if let Some(trace) = frame_trace.as_mut() {
                            trace.sample.complete_frame_replacement = complete_frame_replacement;
                        }
                        initial_draw = initial_fill;
                        let width = panel_width as usize;
                        let height = panel_height as usize;
                        let order = startup_draw.order(&pending, frame_buffer);
                        let check_binary = full_repaint && binary_du_repaint_guard(
                            &pending, (panel_width, panel_height), rotation_changed,
                            force_full, sleep_token.is_some(), self.dithering.requested(),
                        ).is_some();
                        draw_error = render_with_settled_mapping(order, frame_buffer, &mut gray_frame_buffer, &mut frame_trace, |_pixels, frame_trace| {
                            if let Some(trace) = frame_trace.as_mut() {
                                trace.sample.rendered = true;
                                trace.sample.initial_frame = initial_draw;
                                trace.sample.stages.slint_render = None;
                            }
                            ()
                        }, |frame_buffer, _pixels, (), frame_trace| {
                            let write_started = frame_trace.as_ref().map(|_| ClockSample::now());
                            let luma = direct.luma.as_slice();
                            let proved_binary = frame_buffer.write_direct_gray_frame(
                                luma, width, height, effective_rotation, black_and_white, check_binary,
                            );
                            if check_binary {
                                direct_all_binary = Some(proved_binary);
                            }
                            if let Some(trace) = frame_trace.as_mut() {
                                trace.sample.stages.framebuffer_write = write_started.map(ClockSample::finish);
                            }
                            dirty_region = Some(PhysicalRect {
                                x: 0,
                                y: 0,
                                width: panel_width,
                                height: panel_height,
                            });
                            if let Some(trace) = frame_trace.as_mut() {
                                trace.sample.dirty_region = dirty_region;
                            }
                        }).err();
                        if draw_error.is_none() {
                            initial_fill = false;
                            last_render_was_rgb = false;
                            last_render_was_direct_gray = true;
                            last_direct_revision = direct_revision;
                        }
                    }
                } else {
                    self.window.draw_if_needed(|renderer| {
                    did_draw = true;
                    let shelf_candidate = self.lifecycle.shelf_render_candidate();
                    frame_trace = self.begin_frame_trace(frame_buffer, false, false,
                        full_repaint, effective_rotation,
                        black_and_white);
                    if let Some(trace) = frame_trace.as_mut() {
                        trace.sample.complete_frame_replacement = complete_frame_replacement;
                    }
                    initial_draw = initial_fill;
                    let width = panel_width as usize;
                    let order = startup_draw.order(&pending, frame_buffer);
                    let rotation = match effective_rotation {
                        90 => RenderingRotation::Rotate90,
                        180 => RenderingRotation::Rotate180,
                        270 => RenderingRotation::Rotate270,
                        _ => RenderingRotation::NoRotation,
                    };
                    if use_rgb {
                        draw_error = render_with_settled_mapping(order, frame_buffer, &mut rgb_buffer, &mut frame_trace, |pixels, frame_trace| {
                            renderer.set_rendering_rotation(rotation);
                            let render_started = frame_trace.as_ref().map(|_| ClockSample::now());
                            let dirty = crate::frame_render::render_scene(renderer, pixels, width, slint_new_buffer);
                            if let Some(candidate) = shelf_candidate {
                                let rendered_ns = monotonic_ns();
                                let origin = dirty.bounding_box_origin();
                                let size = dirty.bounding_box_size();
                                let rendered = PhysicalRect { x: origin.x, y: origin.y, width: size.width, height: size.height };
                                if covers_window(Some(rendered), panel_width, panel_height) {
                                    shelf_sample = Some(candidate.rendered(rendered_ns, order));
                                } else {
                                    self.lifecycle.retire_shelf_render_trace();
                                }
                            }
                            if let Some(trace) = frame_trace.as_mut() {
                                trace.sample.rendered = true;
                                trace.sample.initial_frame = initial_draw;
                                trace.sample.stages.slint_render = render_started.map(ClockSample::finish);
                            }
                            observe_rgb_frame(frame_trace.as_mut(), pixels);
                            dirty
                        }, |frame_buffer, pixels, dirty, frame_trace| {
                            let origin = dirty.bounding_box_origin();
                            let size = dirty.bounding_box_size();
                            let (x0, y0) = (origin.x as usize, origin.y as usize);
                            let (w, h) = (size.width as usize, size.height as usize);

                            let write_started = frame_trace.as_ref().map(|_| ClockSample::now());
                            let gray = &mut gray_buffer[..w];
                            for row in 0..h {
                                let start = (y0 + row) * width + x0;
                                let rgb = &pixels[start..start + w];
                                if black_and_white {
                                    for (g, p) in gray.iter_mut().zip(rgb.iter()) {
                                        let value = ((77 * p.r as u32 + 150 * p.g as u32 + 29 * p.b as u32) >> 8) as u8;
                                        *g = if value < 128 { 0x00 } else { 0xff };
                                    }
                                } else {
                                    for (g, p) in gray.iter_mut().zip(rgb.iter()) {
                                        *g = ((77 * p.r as u32 + 150 * p.g as u32 + 29 * p.b as u32) >> 8) as u8;
                                    }
                                }
                                frame_buffer.write_line(y0 + row, x0..x0 + w, gray);
                            }
                            if let Some(trace) = frame_trace.as_mut() {
                                trace.sample.stages.framebuffer_write = write_started.map(ClockSample::finish);
                            }

                            dirty_region = Some(PhysicalRect {
                                x: origin.x,
                                y: origin.y,
                                width: size.width,
                                height: size.height,
                            });
                            if let Some(trace) = frame_trace.as_mut() {
                                trace.sample.dirty_region = dirty_region;
                            }
                        }).err();
                    } else {
                        draw_error = render_with_settled_mapping(order, frame_buffer, &mut gray_frame_buffer, &mut frame_trace, |pixels, frame_trace| {
                            renderer.set_rendering_rotation(rotation);
                            let render_started = frame_trace.as_ref().map(|_| ClockSample::now());
                            let dirty = crate::frame_render::render_scene(renderer, pixels, width, slint_new_buffer);
                            if let Some(candidate) = shelf_candidate {
                                let rendered_ns = monotonic_ns();
                                let origin = dirty.bounding_box_origin();
                                let size = dirty.bounding_box_size();
                                let rendered = PhysicalRect { x: origin.x, y: origin.y, width: size.width, height: size.height };
                                if covers_window(Some(rendered), panel_width, panel_height) {
                                    shelf_sample = Some(candidate.rendered(rendered_ns, order));
                                } else {
                                    self.lifecycle.retire_shelf_render_trace();
                                }
                            }
                            if let Some(trace) = frame_trace.as_mut() {
                                trace.sample.rendered = true;
                                trace.sample.initial_frame = initial_draw;
                                trace.sample.stages.slint_render = render_started.map(ClockSample::finish);
                            }
                            dirty
                        }, |frame_buffer, pixels, dirty, frame_trace| {
                            let origin = dirty.bounding_box_origin();
                            let size = dirty.bounding_box_size();
                            let (x0, y0) = (origin.x as usize, origin.y as usize);
                            let (w, h) = (size.width as usize, size.height as usize);

                            let write_started = frame_trace.as_ref().map(|_| ClockSample::now());
                            if black_and_white {
                                let gray = &mut gray_buffer[..w];
                                for row in 0..h {
                                    let start = (y0 + row) * width + x0;
                                    let row_bytes = crate::frame_render::Gray8Pixel::as_bytes(&pixels[start..start + w]);
                                    for (g, &value) in gray.iter_mut().zip(row_bytes.iter()) {
                                        *g = if value < 128 { 0x00 } else { 0xff };
                                    }
                                    frame_buffer.write_line(y0 + row, x0..x0 + w, gray);
                                }
                            } else {
                                for row in 0..h {
                                    let start = (y0 + row) * width + x0;
                                    let row_bytes = crate::frame_render::Gray8Pixel::as_bytes(&pixels[start..start + w]);
                                    frame_buffer.write_line(y0 + row, x0..x0 + w, row_bytes);
                                }
                            }
                            if let Some(trace) = frame_trace.as_mut() {
                                trace.sample.stages.framebuffer_write = write_started.map(ClockSample::finish);
                            }

                            dirty_region = Some(PhysicalRect {
                                x: origin.x,
                                y: origin.y,
                                width: size.width,
                                height: size.height,
                            });
                            if let Some(trace) = frame_trace.as_mut() {
                                trace.sample.dirty_region = dirty_region;
                            }
                        }).err();
                    }
                    if draw_error.is_none() {
                        initial_fill = false;
                        last_render_was_rgb = use_rgb;
                        last_render_was_direct_gray = false;
                    }
                    });
                }
                if let Some(error) = draw_error { return Err(error); }
                if complete_frame_replacement && !did_draw {
                    frame_trace = self.begin_frame_trace(frame_buffer, false, false,
                        true, effective_rotation, black_and_white);
                    if let Some(trace) = frame_trace.as_mut() {
                        trace.sample.complete_frame_replacement = true;
                    }
                    return Err(PlatformError::Other("complete-frame replacement did not render the current scene".into()));
                }
                // All framebuffer writes above are complete before an ioctl is
                // issued. The existing descriptor and detected ABI are reused.
                // A full rewrite and a flashing waveform are independent.
                // Retain every mapping/dithering barrier, but allow an explicit
                // DU scene replacement only after proving the whole new image
                // is binary and no lifecycle or rotation protection applies.
                let binary_du_repaint = did_draw && full_repaint && if let Some(direct) = direct_gray.as_ref() {
                    if let Some(all_binary) = direct_all_binary {
                        all_binary && binary_du_repaint_guard(
                            &pending, (panel_width, panel_height), rotation_changed,
                            force_full, sleep_token.is_some(), self.dithering.requested(),
                        ).is_some_and(|expected| direct.luma.len() == expected)
                    } else {
                        binary_du_repaint_allowed_bytes(
                            &pending, &direct.luma, (panel_width, panel_height), rotation_changed,
                            force_full, sleep_token.is_some(), self.dithering.requested(),
                        )
                    }
                } else if use_rgb {
                    binary_du_repaint_allowed(
                        &pending, &rgb_buffer, (panel_width, panel_height), rotation_changed,
                        force_full, sleep_token.is_some(), self.dithering.requested(),
                    )
                } else {
                    binary_du_repaint_allowed_gray(
                        &pending, &gray_frame_buffer, (panel_width, panel_height), rotation_changed,
                        force_full, sleep_token.is_some(), self.dithering.requested(),
                    )
                };
                if did_draw && full_repaint && !binary_du_repaint {
                    let fast_startup_du = initial_draw && !complete_frame_replacement
                        && sleep_token.is_none() && self.lifecycle.take_fast_initial_startup_du();
                    let submit_started = frame_trace.as_ref().map(|_| ClockSample::now());
                    let submission = if fast_startup_du {
                        frame_buffer.refresh_full_du()
                    } else {
                        frame_buffer.refresh_full()
                    };
                    if let Some(sample) = shelf_sample.as_mut() {
                        sample.observe_submission(frame_buffer, submission, true);
                    }
                    if let Some(trace) = frame_trace.as_mut() {
                        trace.sample.stages.refresh_submit = submit_started.map(ClockSample::finish);
                        trace.sample.refresh_region = Some(PhysicalRect { x: 0, y: 0,
                            width: panel_width, height: panel_height });
                        trace.sample.refresh_waveform = Some(if fast_startup_du {
                            crate::RefreshWaveform::Du
                        } else {
                            crate::RefreshWaveform::Gc16
                        });
                        trace.sample.refresh_flashing = Some(!fast_startup_du);
                        trace.sample.refresh_ioctl_attempts = submission.ioctl_attempts;
                        trace.sample.refresh_abi = submission.refresh_abi;
                        trace.sample.refresh_accepted = Some(submission.accepted);
                        trace.sample.accepted_update_marker = submission.update_marker;
                        trace.sample.refresh_errno = submission.last_errno;
                        trace.sample.hardware_y4_available = Some(self.dithering.hardware_y4_available());
                        trace.sample.hardware_y4_applied = Some(submission.accepted
                            && submission.y4_attempted && !submission.software_dither_fallback);
                        trace.sample.software_dither_fallback = Some(submission.software_dither_fallback
                            || trace.sample.software_dither_fallback == Some(true));
                    }
                    finish_frame_submission(frame_buffer, &submission, &mut frame_trace,
                        &self.first_frame_signal, FirstFrameSubmission {
                            initial: initial_draw, rendered: did_draw, full: full_repaint,
                            active: initial_draw && !self.lifecycle.is_suspended()
                                && !self.quit_flag.load(Ordering::SeqCst),
                            sleep_pending: sleep_token.is_some(),
                        }, sleep_token.is_some() || complete_frame_replacement)?;
                } else if let Some(refresh) = crate::refresh::resolve(
                    pending,
                    dirty_region,
                    panel_width,
                    panel_height,
                    (applied_rotation + render_offset) % 360,
                ) {
                    let refresh = frame_buffer.resolve_dithering(refresh);
                    if frame_trace.is_none() {
                        frame_trace = self.begin_frame_trace(frame_buffer, false, false,
                            false, (applied_rotation + render_offset) % 360, black_and_white);
                    }
                    if !did_draw {
                        // Even a refresh of unchanged pixels must not replace the
                        // one outstanding marker before its completion is known.
                        with_settled_mapping(frame_buffer, &mut frame_trace, |_, _| ())?;
                    }
                    let submit_started = frame_trace.as_ref().map(|_| ClockSample::now());
                    let submission = frame_buffer.refresh_planned(refresh);
                    if let Some(sample) = shelf_sample.as_mut() {
                        sample.observe_submission(frame_buffer, submission, submission.software_dither_fallback
                            || covers_window(Some(refresh.region), panel_width, panel_height));
                    }
                    if let Some(trace) = frame_trace.as_mut() {
                        trace.sample.stages.refresh_submit = submit_started.map(ClockSample::finish);
                        trace.sample.refresh_region = Some(if submission.software_dither_fallback {
                            PhysicalRect { x: 0, y: 0, width: panel_width, height: panel_height }
                        } else { refresh.region });
                        trace.sample.refresh_waveform = Some(refresh.waveform);
                        trace.sample.refresh_flashing = Some(refresh.flashing || submission.software_dither_fallback);
                        trace.sample.refresh_ioctl_attempts = submission.ioctl_attempts;
                        trace.sample.refresh_abi = submission.refresh_abi;
                        trace.sample.refresh_accepted = Some(submission.accepted);
                        trace.sample.accepted_update_marker = submission.update_marker;
                        trace.sample.refresh_errno = submission.last_errno;
                        trace.sample.hardware_y4_available = Some(self.dithering.hardware_y4_available());
                        trace.sample.hardware_y4_applied = Some(submission.accepted
                            && submission.y4_attempted && !submission.software_dither_fallback);
                        trace.sample.software_dither_fallback = Some(submission.software_dither_fallback
                            || trace.sample.software_dither_fallback == Some(true));
                    }
                    finish_frame_submission(frame_buffer, &submission, &mut frame_trace,
                        &self.first_frame_signal, FirstFrameSubmission {
                            initial: initial_draw, rendered: did_draw,
                            full: full_repaint && (submission.software_dither_fallback
                                || refresh.region.x == 0 && refresh.region.y == 0
                                    && refresh.region.width == panel_width
                                    && refresh.region.height == panel_height),
                            active: initial_draw && !self.lifecycle.is_suspended()
                                && !self.quit_flag.load(Ordering::SeqCst),
                            sleep_pending: sleep_token.is_some(),
                        }, complete_frame_replacement)?;
                }
                if let Some(sample) = shelf_sample.as_mut() {
                    sample.observe_driver_completion(frame_buffer);
                }
                if did_draw {
                    applied_dithering = dithering_revision;
                }
                Ok(())
            });
            if let Some(sample) = shelf_sample {
                self.lifecycle.emit_shelf_render(sample);
            }
            match frame_result {
                Ok(Ok(())) => {},
                Ok(Err(error)) | Err(error) => {
                    // Finish the failed observation only after releasing the
                    // framebuffer/lifecycle borrow, then stop this display loop.
                    if let Some(trace) = frame_trace.take() { trace.finish(); }
                    return Err(error);
                }
            }
            if let Some(token) = sleep_token.filter(|_| did_draw) {
                // This is a separate barrier from wake/reorientation input
                // draining: its completion must let application timers run so
                // the deferred persistence and its deadline can advance.
                self.lifecycle.complete_sleep_presentation(token)
                    .map_err(|error| PlatformError::Other(error.to_string()))?;
            } else if force_full && did_draw {
                let lifecycle_started = frame_trace.as_ref().map(|_| ClockSample::now());
                self.lifecycle.complete_full_redraw()?;
                last_interaction = Instant::now();
                if let Some(trace) = frame_trace.as_mut() {
                    trace.sample.stages.lifecycle_complete = lifecycle_started.map(ClockSample::finish);
                }
            }
            if let Some(trace) = frame_trace {
                // Diagnostic callbacks run outside framebuffer and lifecycle borrows.
                trace.finish();
            }
        }

        match wakeup::failure(&self.queue, &self.quit_flag) {
            Some(message) => Err(PlatformError::Other(message)),
            None => Ok(()),
        }
    }
}

fn fd_readable_nonblocking(fd: libc::c_int) -> bool {
    if fd < 0 {
        return false;
    }
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is a valid single-element pollfd struct for the duration of poll(2).
    unsafe { libc::poll(&mut pfd, 1, 0) > 0 && (pfd.revents & libc::POLLIN) != 0 }
}

fn binary_du_repaint_guard(
    pending: &PendingRefresh,
    panel_size: (u32, u32),
    rotation_changed: bool,
    lifecycle_forced: bool,
    sleep_pending: bool,
    hardware_y4_requested: bool,
) -> Option<usize> {
    if rotation_changed || lifecycle_forced || sleep_pending || hardware_y4_requested
        || !pending.is_nonflashing_du_repaint()
    {
        return None;
    }
    (panel_size.0 as usize).checked_mul(panel_size.1 as usize).filter(|&expected| expected != 0)
}

fn binary_du_repaint_allowed(
    pending: &PendingRefresh,
    pixels: &[Rgb8Pixel],
    panel_size: (u32, u32),
    rotation_changed: bool,
    lifecycle_forced: bool,
    sleep_pending: bool,
    hardware_y4_requested: bool,
) -> bool {
    let Some(expected) = binary_du_repaint_guard(
        pending, panel_size, rotation_changed, lifecycle_forced, sleep_pending, hardware_y4_requested,
    ) else {
        return false;
    };
    pixels.len() == expected && pixels.iter().all(|pixel| {
        pixel.r == pixel.g && pixel.g == pixel.b && matches!(pixel.r, 0 | 255)
    })
}

fn binary_du_repaint_allowed_bytes(
    pending: &PendingRefresh,
    bytes: &[u8],
    panel_size: (u32, u32),
    rotation_changed: bool,
    lifecycle_forced: bool,
    sleep_pending: bool,
    hardware_y4_requested: bool,
) -> bool {
    let Some(expected) = binary_du_repaint_guard(
        pending, panel_size, rotation_changed, lifecycle_forced, sleep_pending, hardware_y4_requested,
    ) else {
        return false;
    };
    bytes.len() == expected && all_binary_bytes(bytes)
}

fn binary_du_repaint_allowed_gray(
    pending: &PendingRefresh,
    pixels: &[crate::frame_render::Gray8Pixel],
    panel_size: (u32, u32),
    rotation_changed: bool,
    lifecycle_forced: bool,
    sleep_pending: bool,
    hardware_y4_requested: bool,
) -> bool {
    binary_du_repaint_allowed_bytes(
        pending,
        crate::frame_render::Gray8Pixel::as_bytes(pixels),
        panel_size,
        rotation_changed,
        lifecycle_forced,
        sleep_pending,
        hardware_y4_requested,
    )
}

#[cfg(test)]
mod binary_du_tests {
    use super::*;
    use crate::refresh::{RefreshArea, RefreshRequest, RefreshWaveform};

    fn pending(area: RefreshArea) -> PendingRefresh {
        let mut pending = PendingRefresh::default();
        pending.test_push(RefreshRequest { waveform: RefreshWaveform::Du, flashing: false, animation: None, area });
        pending
    }

    fn pixels() -> [Rgb8Pixel; 4] {
        [Rgb8Pixel { r: 0, g: 0, b: 0 }, Rgb8Pixel { r: 255, g: 255, b: 255 },
         Rgb8Pixel { r: 255, g: 255, b: 255 }, Rgb8Pixel { r: 0, g: 0, b: 0 }]
    }

    fn allowed(pending: &PendingRefresh, pixels: &[Rgb8Pixel]) -> bool {
        binary_du_repaint_allowed(pending, pixels, (2, 2), false, false, false, false)
    }

    #[test]
    fn complete_binary_pixels_allow_du_for_dirty_and_complete_rewrites() {
        for area in [RefreshArea::Dirty, RefreshArea::Full] {
            let binary_gray = [
                crate::frame_render::Gray8Pixel(0),
                crate::frame_render::Gray8Pixel(255),
                crate::frame_render::Gray8Pixel(255),
                crate::frame_render::Gray8Pixel(0),
            ];
            assert!(binary_du_repaint_allowed_gray(&pending(area), &binary_gray, (2, 2), false, false, false, false));
            let mut non_binary = binary_gray;
            non_binary[1] = crate::frame_render::Gray8Pixel(128);
            assert!(!binary_du_repaint_allowed_gray(&pending(area), &non_binary, (2, 2), false, false, false, false));
            assert!(allowed(&pending(area), &pixels()));
        }
    }

    #[test]
    fn gray_colored_or_incomplete_images_never_bypass_the_full_refresh_guard() {
        let pending = pending(RefreshArea::Full);
        for pixel in [Rgb8Pixel { r: 1, g: 1, b: 1 }, Rgb8Pixel { r: 128, g: 128, b: 128 },
                      Rgb8Pixel { r: 255, g: 0, b: 0 }] {
            let mut image = pixels();
            image[3] = pixel;
            assert!(!allowed(&pending, &image));
        }
        assert!(!allowed(&pending, &[]));
        assert!(!allowed(&pending, &pixels()[..3]));
        assert!(!binary_du_repaint_allowed(&pending, &pixels(), (0, 0), false, false, false, false));
    }

    #[test]
    fn y4_intent_rotation_lifecycle_and_sleep_keep_the_strong_full_refresh_path() {
        let pending = pending(RefreshArea::Dirty);
        for blocked in 0..4 {
            assert!(!binary_du_repaint_allowed(&pending, &pixels(), (2, 2),
                blocked == 0, blocked == 1, blocked == 2, blocked == 3));
        }
        let dithering = DitheringHandle::for_test(true);
        dithering.set_hardware_y4(true);
        dithering.reject_hardware();
        assert!(dithering.requested());
        assert!(!binary_du_repaint_allowed(&pending, &pixels(), (2, 2), false, false, false,
                                          dithering.requested()));
    }

    #[test]
    fn manual_clear_and_gray_overlay_requests_are_never_weakened_by_binary_pixels() {
        let mut pending = pending(RefreshArea::Dirty);
        pending.test_push(RefreshRequest::full());
        assert!(!allowed(&pending, &pixels()));
        let mut pending = self::pending(RefreshArea::Full);
        pending.test_push(RefreshRequest { waveform: RefreshWaveform::Auto, flashing: false,
                                           animation: None, area: RefreshArea::Dirty });
        assert!(!allowed(&pending, &pixels()));
    }
}

#[derive(Default)]
struct StartupDraw {
    current: bool,
    initial: bool,
    lifecycle_forced: bool,
    rotation_changed: bool,
    dithering_changed: bool,
    hardware_y4: bool,
    bilevel: bool,
}

impl StartupDraw {
    fn order(&self, pending: &PendingRefresh, framebuffer: &crate::framebuffer::Framebuffer) -> DrawOrder {
        if self.initial { return DrawOrder::InitialFill; }
        if self.current && !self.lifecycle_forced && !self.rotation_changed && !self.dithering_changed
            && !self.hardware_y4 && !self.bilevel && pending.initial_full
            && framebuffer.last_accepted_update_marker().is_some_and(|marker| marker != 0
                && Some(marker) != framebuffer.last_completed_update_marker())
            && framebuffer.require_known_dithering_delivery().is_ok()
        {
            DrawOrder::PrivateRenderFirst
        } else {
            DrawOrder::WaitFirst
        }
    }
}

fn render_with_settled_mapping<P, Region>(
    order: DrawOrder,
    framebuffer: &mut crate::framebuffer::Framebuffer,
    pixels: &mut [P],
    trace: &mut Option<Recording>,
    render: impl FnOnce(&mut [P], &mut Option<Recording>) -> Region,
    write: impl FnOnce(&mut crate::framebuffer::Framebuffer, &[P], Region, &mut Option<Recording>),
) -> Result<(), PlatformError> {
    if order == DrawOrder::PrivateRenderFirst {
        let region = render(pixels, trace);
        return with_settled_mapping(framebuffer, trace, |framebuffer, trace| write(framebuffer, pixels, region, trace));
    }
    with_settled_mapping(framebuffer, trace, |framebuffer, trace| {
        if order == DrawOrder::InitialFill {
            let started = trace.as_ref().map(|_| ClockSample::now());
            framebuffer.fill(0xff);
            if let Some(recording) = trace.as_mut() {
                recording.sample.stages.initial_fill = started.map(ClockSample::finish);
            }
        }
        let region = render(pixels, trace);
        write(framebuffer, pixels, region, trace);
    })
}

fn with_settled_mapping<T>(framebuffer: &mut crate::framebuffer::Framebuffer,
    trace: &mut Option<Recording>,
    write: impl FnOnce(&mut crate::framebuffer::Framebuffer, &mut Option<Recording>) -> T)
    -> Result<T, PlatformError>
{
    if let Some(recording) = trace.as_mut() {
        recording.sample.preceding_update_marker = framebuffer.last_accepted_update_marker();
        recording.sample.completed_update_marker = framebuffer.last_completed_update_marker();
    }
    let wait_started = trace.as_ref().map(|_| ClockSample::now());
    let mut entered_writer = false;
    let result = framebuffer.write_after_pending_update(|framebuffer| {
        entered_writer = true;
        if let Some(recording) = trace.as_mut() {
            recording.sample.stages.preceding_update_wait = wait_started.map(ClockSample::finish);
            recording.sample.completed_update_marker = framebuffer.last_completed_update_marker();
        }
        write(framebuffer, trace)
    });
    if !entered_writer {
        if let Some(recording) = trace.as_mut() {
            recording.sample.stages.preceding_update_wait = wait_started.map(ClockSample::finish);
            recording.sample.completed_update_marker = framebuffer.last_completed_update_marker();
            recording.sample.completion_errno = result.as_ref().err().and_then(std::io::Error::raw_os_error);
        }
    }
    result.map_err(|error| PlatformError::Other(format!("failed to settle preceding display update; further native writes are blocked: {error}")))
}

#[derive(Clone, Copy, Default)]
struct FirstFrameSubmission {
    initial: bool,
    rendered: bool,
    full: bool,
    active: bool,
    sleep_pending: bool,
}

fn finish_frame_submission(framebuffer: &crate::framebuffer::Framebuffer,
    submission: &crate::framebuffer::RefreshSubmission, trace: &mut Option<Recording>,
    signal: &FirstFrameSignalHandle, frame: FirstFrameSubmission, complete: bool)
    -> Result<(), PlatformError>
{
    framebuffer.require_known_dithering_delivery()
        .map_err(|error| PlatformError::Other(format!("display delivery is uncertain; further native writes are blocked: {error}")))?;
    if frame.initial && frame.rendered && frame.full && frame.active && !frame.sleep_pending
        && submission.accepted && !submission.dithering_delivery_uncertain
        && submission.update_marker.is_some_and(|marker| marker != 0
            && Some(marker) == framebuffer.last_accepted_update_marker())
    {
        // The Slint renderer borrow has ended. Only a one-shot background
        // channel is notified while the framebuffer remains exclusively borrowed.
        let accepted_monotonic_ns = trace.as_ref()
            .and_then(|recording| recording.sample.stages.refresh_submit)
            .and_then(|timing| timing.finished_monotonic_ns);
        signal.submitted(FirstFrameNotice { accepted_monotonic_ns });
    }
    if complete {
        complete_frame_update(framebuffer, submission, trace)?;
    }
    Ok(())
}

fn complete_frame_update(framebuffer: &crate::framebuffer::Framebuffer,
    submission: &crate::framebuffer::RefreshSubmission, trace: &mut Option<Recording>)
    -> Result<(), PlatformError>
{
    let wait_started = trace.as_ref().map(|_| ClockSample::now());
    let result = framebuffer.complete_replacement_checked(submission);
    if let Some(recording) = trace.as_mut() {
        recording.sample.stages.refresh_complete_wait = wait_started.map(ClockSample::finish);
        recording.sample.completed_update_marker = framebuffer.last_completed_update_marker();
        recording.sample.completion_errno = result.as_ref().err().and_then(std::io::Error::raw_os_error);
        recording.sample.driver_completion_observed = result.is_ok() && submission.accepted
            && submission.update_marker.is_some()
            && submission.update_marker == framebuffer.last_completed_update_marker();
    }
    result.map_err(|error| PlatformError::Other(format!("complete-frame presentation did not complete; further native writes are blocked: {error}")))
}

#[cfg(test)]
#[path = "platform_frame_tests.rs"]
mod frame_transaction_tests;

fn rotated_size(size: (u32, u32), rotation: u32, launch_offset: u32) -> slint::PhysicalSize {
    if (rotation + launch_offset).is_multiple_of(180) {
        slint::PhysicalSize::new(size.0, size.1)
    } else {
        slint::PhysicalSize::new(size.1, size.0)
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use std::sync::mpsc;

    fn arm_first_frame(platform: &KindlePlatform) -> (FirstFrameSignalHandle, mpsc::Receiver<FirstFrameNotice>) {
        let signal = platform.first_frame_signal_handle();
        let (sender, receiver) = mpsc::channel();
        signal.arm(sender).unwrap();
        (signal, receiver)
    }

    fn assert_first_frame_retired(signal: &FirstFrameSignalHandle, receiver: &mpsc::Receiver<FirstFrameNotice>) {
        assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        let (sender, _) = mpsc::channel();
        assert_eq!(signal.arm(sender), Err(crate::FirstFrameSignalError::Retired));
    }

    fn sleeping_platform() -> KindlePlatform {
        let platform = KindlePlatform::new(
            Arc::new(Mutex::new(None)),
            Rc::new(RefCell::new(None)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(0)),
        )
        .unwrap();
        platform.lifecycle_handle().suspend().unwrap();
        platform
    }

    #[test]
    fn a_sleeping_loop_executes_control_and_quit_without_opening_native_devices() {
        let platform = KindlePlatform::new(
            Arc::new(Mutex::new(None)),
            Rc::new(RefCell::new(None)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU32::new(0)),
        )
        .unwrap();
        let (first_frame_signal, first_frame_receiver) = arm_first_frame(&platform);
        let lifecycle = platform.lifecycle_handle();
        lifecycle.suspend().unwrap();
        let observed = Arc::new(AtomicBool::new(false));
        let ran = observed.clone();
        let quit = platform.quit_flag.clone();
        platform
            .new_event_loop_proxy()
            .unwrap()
            .invoke_from_event_loop(Box::new(move || {
                ran.store(true, Ordering::SeqCst);
                quit.store(true, Ordering::SeqCst);
            }))
            .unwrap();
        platform.run_event_loop().unwrap();
        assert!(observed.load(Ordering::SeqCst));
        assert!(lifecycle.is_suspended());
        assert_first_frame_retired(&first_frame_signal, &first_frame_receiver);
    }

    #[test]
    fn quit_cancels_the_rest_of_a_control_batch_before_any_native_work() {
        let platform = sleeping_platform();
        let proxy = platform.new_event_loop_proxy().unwrap();
        let quitter = platform.new_event_loop_proxy().unwrap();
        proxy
            .invoke_from_event_loop(Box::new(move || quitter.quit_event_loop().unwrap()))
            .unwrap();
        let ran = Arc::new(AtomicBool::new(false));
        let second = ran.clone();
        let (sender, receiver) = mpsc::channel::<()>();
        proxy
            .invoke_from_event_loop(Box::new(move || {
                second.store(true, Ordering::SeqCst);
                drop(sender);
            }))
            .unwrap();
        platform.run_event_loop().unwrap();
        assert!(!ran.load(Ordering::SeqCst));
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(platform.lifecycle_handle().is_suspended());
        assert!(platform.lifecycle_handle().resume().is_err());
    }

    #[test]
    fn queue_capacity_failure_returns_through_native_lifecycle_cleanup() {
        let platform = sleeping_platform();
        let (first_frame_signal, first_frame_receiver) = arm_first_frame(&platform);
        let proxy = platform.new_event_loop_proxy().unwrap();
        for _ in 0..wakeup::MAX_QUEUED_CLOSURES {
            proxy.invoke_from_event_loop(Box::new(|| {})).unwrap();
        }
        assert!(proxy.invoke_from_event_loop(Box::new(|| {})).is_err());
        let error = platform.run_event_loop().unwrap_err();
        assert!(format!("{error}").contains("capacity"));
        assert!(platform.lifecycle_handle().is_suspended());
        assert!(wakeup::queue_is_empty(&platform.queue, &platform.quit_flag));
        assert!(platform.lifecycle_handle().resume().is_err());
        assert_first_frame_retired(&first_frame_signal, &first_frame_receiver);
    }

    #[test]
    fn dropping_the_platform_releases_pending_work_even_with_live_proxies() {
        let platform = sleeping_platform();
        let (first_frame_signal, first_frame_receiver) = arm_first_frame(&platform);
        let lifecycle = platform.lifecycle_handle();
        let proxy = platform.new_event_loop_proxy().unwrap();
        let (sender, receiver) = mpsc::channel::<()>();
        proxy
            .invoke_from_event_loop(Box::new(move || drop(sender)))
            .unwrap();
        drop(platform);
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(lifecycle.is_suspended());
        assert!(lifecycle.resume().is_err());
        assert!(proxy.invoke_from_event_loop(Box::new(|| {})).is_err());
        proxy.quit_event_loop().unwrap();
        assert_first_frame_retired(&first_frame_signal, &first_frame_receiver);
    }

    #[test]
    fn a_panicking_control_callback_still_closes_admission_and_releases_captures() {
        let platform = sleeping_platform();
        let (first_frame_signal, first_frame_receiver) = arm_first_frame(&platform);
        let proxy = platform.new_event_loop_proxy().unwrap();
        proxy
            .invoke_from_event_loop(Box::new(|| panic!("controlled callback failure")))
            .unwrap();
        let (sender, receiver) = mpsc::channel::<()>();
        proxy
            .invoke_from_event_loop(Box::new(move || drop(sender)))
            .unwrap();
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| platform.run_event_loop()));
        assert!(result.is_err());
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(wakeup::queue_is_empty(&platform.queue, &platform.quit_flag));
        assert!(platform.lifecycle_handle().resume().is_err());
        assert!(proxy.invoke_from_event_loop(Box::new(|| {})).is_err());
        assert_first_frame_retired(&first_frame_signal, &first_frame_receiver);
    }
}

fn duration_to_ms(d: Duration) -> libc::c_int {
    // Round up to at least 1 ms. A timeout of 0 makes poll skip the wait
    // entirely, which would spin the CPU if a tiny timer kept re-firing.
    d.as_millis().clamp(1, libc::c_int::MAX as u128) as libc::c_int
}

impl Drop for KindlePlatform {
    fn drop(&mut self) {
        self.first_frame_signal.retire();
        let pending = wakeup::close_and_take_pending(&self.queue, &self.quit_flag);
        self.lifecycle.release_event_loop_io();
        drop(pending);
    }
}

/// Devices with an accelerometer let the framework flip its UI 180° when
/// held the other way up. Touch input then already arrives flipped, but the
/// framebuffer does not, so rendering has to compensate by whatever the
/// framework thinks is up when the app starts.
fn launch_render_offset() -> u32 {
    launch_render_offset_with(has_accelerometer(), |program, arguments, _timeout, limit| {
        let output = std::process::Command::new(program).args(arguments).output()?;
        if !output.status.success() {
            return Err(std::io::Error::other("orientation query command failed"));
        }
        let mut bytes = output.stdout;
        bytes.truncate(limit);
        String::from_utf8(bytes).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid utf-8"))
    })
}

fn resolved_render_offset(staged: Option<u32>, legacy_query: impl FnOnce() -> u32) -> u32 {
    staged.unwrap_or_else(legacy_query)
}

fn launch_render_offset_with(
    accelerometer: bool,
    query: impl FnOnce(&Path, &[&str], Duration, usize) -> std::io::Result<String>,
) -> u32 {
    if !accelerometer {
        return 0;
    }
    let flipped = match query(
        Path::new("lipc-get-prop"),
        &["com.lab126.winmgr", "accelerometer"],
        Duration::from_secs(2),
        64,
    ) {
        Ok(orientation) => orientation.trim() == "D",
        Err(error) => {
            log::warn!("bounded startup orientation query failed: {error}");
            false
        }
    };
    if flipped { 180 } else { 0 }
}

#[cfg(test)]
mod orientation_tests {
    use super::*;

    #[test]
    fn explicitly_staged_portrait_offsets_never_execute_the_legacy_query() {
        for orientation in [
            crate::NativePortraitOrientation::Up,
            crate::NativePortraitOrientation::Down,
        ] {
            assert_eq!(
                resolved_render_offset(Some(orientation.render_offset()), || panic!(
                    "the owning launcher already observed orientation"
                )),
                orientation.render_offset(),
            );
        }
        assert_eq!(resolved_render_offset(None, || 180), 180);
    }

    #[test]
    fn startup_orientation_query_has_a_deadline_and_small_output_budget() {
        let rotation =
            launch_render_offset_with(true, |program, arguments, timeout, output_limit| {
                assert_eq!(program, Path::new("lipc-get-prop"));
                assert_eq!(arguments, ["com.lab126.winmgr", "accelerometer"]);
                assert_eq!(timeout, Duration::from_secs(2));
                assert_eq!(output_limit, 64);
                Ok("D\n".to_owned())
            });
        assert_eq!(rotation, 180);
    }

    #[test]
    fn startup_orientation_failure_preserves_the_upright_fallback() {
        let rotation = launch_render_offset_with(true, |_, _, _, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "controlled query timeout",
            ))
        });
        assert_eq!(rotation, 0);
    }

    #[test]
    fn a_device_without_an_accelerometer_does_not_spawn_a_query() {
        assert_eq!(
            launch_render_offset_with(false, |_, _, _, _| panic!("query must be skipped")),
            0
        );
    }
}
