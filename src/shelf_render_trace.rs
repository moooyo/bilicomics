//! Unified `slint_backend_kindle::FrameObserver` bridge for BiliComics.
//!
//! Coordinates three independent BiliComics concerns on top of the shared
//! `kindle-dev-kit` backend without modifying the backend itself:
//! 1. One-shot `FirstFrameSignalHandle` admission after the first accepted full SEND.
//! 2. Opt-in qualifying startup Shelf observation (`--shelf-render-trace` +
//!    `--startup-phases`), requesting a single `WAIT_FOR_UPDATE_COMPLETE` wait
//!    strictly for that qualifying Shelf frame and never for ordinary frames.
//! 3. Opt-in `--performance-trace` native frame records correlated to the active
//!    reader operation ID.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bilicomics::performance::{
    self,
    native_trace::{
        FirstFrameNotice, FirstFrameSignalHandle, NativeFrameSample, SharedShelfScene,
        ShelfRenderOrder, ShelfRenderSample, ShelfRenderScene, ShelfRenderSubmission, ShelfState,
    },
};
use slint_backend_kindle::{
    FrameCompletionEvent, FrameObserver, FrameSubmissionEvent, KindleBackend, RefreshWaveform,
};

use crate::prepared_handoff::PreparedHandoff;

struct PendingShelf {
    sample: ShelfRenderSample,
    frame: NativeFrameSample,
}

struct UnifiedBiliObserver {
    first_frame_signal: FirstFrameSignalHandle,
    shelf_trace_enabled: bool,
    startup_phases_enabled: bool,
    perf_trace_enabled: bool,
    shelf_scene: SharedShelfScene,
    handoff: Option<Arc<PreparedHandoff>>,
    reader_operation_id: Arc<AtomicU64>,
    shelf_retired: bool,
    pending_shelf: Option<PendingShelf>,
    pending_perf_frame: Option<NativeFrameSample>,
}

impl UnifiedBiliObserver {
    fn emit_shelf_sample(&self, sample: ShelfRenderSample) {
        if let Some(handoff) = &self.handoff {
            handoff.qualify_shelf(sample.rendered_monotonic_ns);
        }
        performance::startup_profile::qualify(sample);
        record_shelf_sample(sample);
    }

    fn emit_perf_frame(&self, frame: NativeFrameSample) {
        if !self.perf_trace_enabled || !performance::enabled() {
            return;
        }
        let dirty = frame.dirty_rect.map(|[x, y, w, h]| {
            serde_json::json!({ "x": x, "y": y, "width": w, "height": h })
        });
        let payload = serde_json::json!({
            "render_sequence": frame.render_sequence,
            "reader_operation_id": frame.reader_operation_id,
            "rendered": true,
            "initial_frame": frame.initial_frame,
            "forced_full": frame.full_refresh,
            "direct_gray": frame.direct_gray,
            "accepted_update_marker": (frame.update_marker != 0).then_some(frame.update_marker),
            "completed_update_marker": frame.completed_monotonic_ns.map(|_| frame.update_marker),
            "dirty_region": dirty,
            "refresh_region": dirty,
            "refresh_waveform": frame.waveform,
            "refresh_flashing": frame.flashing,
            "refresh_accepted": frame.update_marker != 0,
            "driver_completion_observed": frame.completed_monotonic_ns.is_some(),
            "panel_completion_observed": false,
            "stages": {
                "slint_render": (!frame.direct_gray).then(|| serde_json::json!({
                    "finished_monotonic_ns": frame.rendered_monotonic_ns,
                })),
                "refresh_submit": {
                    "finished_monotonic_ns": frame.submitted_monotonic_ns,
                },
                "refresh_complete_wait": frame.completed_monotonic_ns.map(|completed| serde_json::json!({
                    "started_monotonic_ns": frame.submitted_monotonic_ns,
                    "finished_monotonic_ns": completed,
                })),
            },
        });
        performance::record_for_id(
            frame.reader_operation_id.unwrap_or(0),
            "native",
            "frame",
            &payload,
        );
    }
}

impl FrameObserver for UnifiedBiliObserver {
    fn wants_completion_wait(&self) -> bool {
        self.pending_shelf.is_some()
    }

    fn on_frame_submitted(&mut self, event: FrameSubmissionEvent) {
        if event.is_initial_fill || event.is_full_refresh {
            self.first_frame_signal.submitted(FirstFrameNotice {
                accepted_monotonic_ns: Some(event.submitted_monotonic_ns),
            });
        }

        let op_raw = self.reader_operation_id.load(Ordering::Acquire);
        let frame = NativeFrameSample {
            render_sequence: event.sequence,
            reader_operation_id: (op_raw != 0).then_some(op_raw),
            rendered_monotonic_ns: event.rendered_monotonic_ns,
            submitted_monotonic_ns: event.submitted_monotonic_ns,
            completed_monotonic_ns: None,
            update_marker: event.update_marker,
            initial_frame: event.is_initial_fill,
            full_refresh: event.is_full_refresh,
            direct_gray: event.is_direct_gray,
            flashing: event.flashing,
            waveform: waveform_name(event.waveform),
            dirty_rect: event.dirty_rect.map(|r| {
                [i64::from(r.x), i64::from(r.y), i64::from(r.width), i64::from(r.height)]
            }),
        };

        if self.shelf_trace_enabled && !self.shelf_retired {
            match self.shelf_scene.get() {
                ShelfRenderScene::Shelf(shelf_state) => {
                    self.shelf_retired = true;
                    let render_order = if event.is_initial_fill {
                        ShelfRenderOrder::InitialFill
                    } else {
                        ShelfRenderOrder::WaitFirst
                    };
                    let submission = (event.update_marker != 0).then_some(ShelfRenderSubmission {
                        update_marker: event.update_marker,
                        submitted_monotonic_ns: event.submitted_monotonic_ns,
                        completed_monotonic_ns: None,
                    });
                    let sample = ShelfRenderSample {
                        shelf_state,
                        render_sequence: event.sequence,
                        render_order,
                        rendered_monotonic_ns: Some(event.rendered_monotonic_ns),
                        submission,
                    };
                    if submission.is_some() {
                        // Wait for `on_frame_completed` to attach `completed_monotonic_ns`.
                        self.pending_shelf = Some(PendingShelf { sample, frame });
                        return;
                    }
                    self.emit_shelf_sample(sample);
                    if self.startup_phases_enabled {
                        performance::startup_profile::native_frame(frame);
                    }
                }
                ShelfRenderScene::Other => {
                    self.shelf_retired = true;
                }
                ShelfRenderScene::Booting | ShelfRenderScene::Blocked => {}
            }
        }

        if self.startup_phases_enabled {
            performance::startup_profile::native_frame(frame);
        }
        if self.perf_trace_enabled {
            self.emit_perf_frame(frame);
        }
        self.pending_perf_frame = None;
    }

    fn on_frame_completed(&mut self, event: FrameCompletionEvent) {
        if let Some(mut pending) = self.pending_shelf.take() {
            if let Some(sub) = pending.sample.submission.as_mut()
                && sub.update_marker == event.update_marker
            {
                sub.completed_monotonic_ns = Some(event.completed_monotonic_ns);
            }
            pending.frame.completed_monotonic_ns = Some(event.completed_monotonic_ns);
            self.emit_shelf_sample(pending.sample);
            if self.startup_phases_enabled {
                performance::startup_profile::native_frame(pending.frame);
            }
            if self.perf_trace_enabled {
                self.emit_perf_frame(pending.frame);
            }
        }
    }
}

pub(crate) fn install_unified_observer(
    backend: &KindleBackend,
    first_frame_signal: FirstFrameSignalHandle,
    shelf_scene: SharedShelfScene,
    handoff: Option<Arc<PreparedHandoff>>,
    reader_operation_id: Arc<AtomicU64>,
    startup_phases_enabled: bool,
) {
    backend.set_unified_frame_observer(UnifiedBiliObserver {
        first_frame_signal,
        shelf_trace_enabled: performance::shelf_render_enabled(),
        startup_phases_enabled,
        perf_trace_enabled: performance::enabled(),
        shelf_scene,
        handoff,
        reader_operation_id,
        shelf_retired: false,
        pending_shelf: None,
        pending_perf_frame: None,
    });
}

fn waveform_name(waveform: RefreshWaveform) -> &'static str {
    match waveform {
        RefreshWaveform::Auto => "auto",
        RefreshWaveform::Gc16 => "gc16",
        RefreshWaveform::Gl16 => "gl16",
        RefreshWaveform::Reagl => "reagl",
        RefreshWaveform::Du => "du",
        RefreshWaveform::A2 => "a2",
    }
}

fn record_shelf_sample(sample: ShelfRenderSample) {
    let shelf_state = match sample.shelf_state {
        ShelfState::Ready => "ready",
        ShelfState::Empty => "empty",
        ShelfState::SignedOut => "signed_out",
    };
    if let Some(rendered_monotonic_ns) = sample.rendered_monotonic_ns {
        let render_order = match sample.render_order {
            ShelfRenderOrder::InitialFill => "initial_fill",
            ShelfRenderOrder::WaitFirst => "wait_then_render",
            ShelfRenderOrder::PrivateRenderFirst => "render_then_wait",
        };
        performance::shelf_render(
            "shelf_rendered",
            &serde_json::json!({
                "shelf_state": shelf_state,
                "render_sequence": sample.render_sequence,
                "render_order": render_order,
                "rendered_monotonic_ns": rendered_monotonic_ns,
            }),
        );
    }
    let Some(submission) = sample.submission else { return; };
    performance::shelf_render(
        "shelf_submitted",
        &serde_json::json!({
            "shelf_state": shelf_state,
            "render_sequence": sample.render_sequence,
            "update_marker": submission.update_marker,
            "submitted_monotonic_ns": submission.submitted_monotonic_ns,
        }),
    );
    if let Some(completed_monotonic_ns) = submission.completed_monotonic_ns {
        performance::shelf_render(
            "shelf_driver_completed",
            &serde_json::json!({
                "shelf_state": shelf_state,
                "render_sequence": sample.render_sequence,
                "update_marker": submission.update_marker,
                "completed_monotonic_ns": completed_monotonic_ns,
            }),
        );
    }
}
