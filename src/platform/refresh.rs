//! BiliComics E-ink refresh policy backed by `kindle-hw::refresh_policy`.

use std::time::Duration;

pub use kindle_hw::refresh_policy::{
    LogicalRect as RefreshRect, ReaderSceneMode as ReaderRefreshScene, RefreshKind, RefreshPlan,
    RefreshPolicyConfig, RefreshReason,
};

/// Default policy configuration for BiliComics: 6 `Ui` list partials followed by
/// 1 full clearing refresh (`list_full_every = 7`), 6-page reader clearing
/// interval with non-flashing `Auto` partial turns, and fixed 2x logical scale.
pub const fn bilicomics_refresh_policy_config() -> RefreshPolicyConfig {
    RefreshPolicyConfig {
        list_full_every: 7,
        ..RefreshPolicyConfig::text_default()
    }
}

/// Policy is separate from the backend's ability to execute a waveform.
///
/// A sink may enqueue these plans for post-render execution. Queue acceptance
/// must not be reported as a completed hardware update by the caller.
#[derive(Debug)]
pub struct RefreshScheduler(kindle_hw::refresh_policy::RefreshScheduler);

impl Default for RefreshScheduler {
    fn default() -> Self {
        Self(kindle_hw::refresh_policy::RefreshScheduler::new(
            bilicomics_refresh_policy_config(),
        ))
    }
}

impl RefreshScheduler {
    pub fn set_reader_interval(&mut self, pages: u32) -> Result<(), &'static str> {
        if !matches!(pages, 0 | 1 | 6 | 12) {
            return Err("reader refresh interval must be 0, 1, 6, or 12");
        }
        self.0.set_reader_full_every(pages);
        Ok(())
    }

    pub fn set_flash_on_navigation(&mut self, enabled: bool) {
        self.0.set_flash_on_navigation(enabled);
    }

    pub fn plan(&mut self, reason: RefreshReason, now: Duration) -> Option<RefreshPlan> {
        self.0.plan(reason, now)
    }

    pub fn plan_with_scene(
        &mut self,
        reason: RefreshReason,
        now: Duration,
        scene: ReaderRefreshScene,
    ) -> Option<RefreshPlan> {
        self.0.plan_with_scene(reason, now, scene)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn six_content_partials_are_followed_by_a_full_refresh() {
        let mut scheduler = RefreshScheduler::default();
        for _ in 0..6 {
            assert_eq!(
                scheduler
                    .plan(RefreshReason::Content, Duration::ZERO)
                    .unwrap()
                    .kind,
                RefreshKind::Ui
            );
        }
        assert_eq!(
            scheduler
                .plan(RefreshReason::Content, Duration::ZERO)
                .unwrap()
                .kind,
            RefreshKind::Full
        );
        assert_eq!(
            scheduler
                .plan(RefreshReason::Content, Duration::ZERO)
                .unwrap()
                .kind,
            RefreshKind::Ui
        );
    }

    #[test]
    fn keyboard_feedback_does_not_spend_or_reset_the_content_refresh_budget() {
        let mut scheduler = RefreshScheduler::default();
        for content_update in 1..=8 {
            for key in 0..96 {
                let now = Duration::from_millis(content_update * 1_000 + key);
                for reason in [RefreshReason::Keyboard, RefreshReason::Keyboard] {
                    let keyboard = scheduler.plan(reason, now).unwrap();
                    assert_eq!(keyboard.kind, RefreshKind::A2);
                    assert_eq!(keyboard.rect, None);
                }

                let released = scheduler
                    .plan(RefreshReason::FeedbackReleased, now)
                    .unwrap();
                assert_eq!(released.kind, RefreshKind::Ui);
                assert_eq!(released.rect, None);
            }

            let content = scheduler
                .plan(RefreshReason::Content, Duration::ZERO)
                .unwrap();
            assert_eq!(
                content.kind,
                if content_update == 7 {
                    RefreshKind::Full
                } else {
                    RefreshKind::Ui
                }
            );
        }
    }

    #[test]
    fn progress_is_rate_limited_without_delaying_other_interactions() {
        let mut scheduler = RefreshScheduler::default();
        assert!(
            scheduler
                .plan(RefreshReason::Progress, Duration::ZERO)
                .is_some()
        );
        assert!(
            scheduler
                .plan(RefreshReason::Progress, Duration::from_millis(999))
                .is_none()
        );
        assert!(
            scheduler
                .plan(RefreshReason::Press, Duration::from_millis(999))
                .is_some()
        );
        assert!(
            scheduler
                .plan(RefreshReason::Progress, Duration::from_secs(1))
                .is_some()
        );
    }

    #[test]
    fn closing_an_overlay_keeps_its_original_rectangle() {
        let mut scheduler = RefreshScheduler::default();
        let rect = RefreshRect {
            x: 20,
            y: 120,
            width: 592,
            height: 480,
        };
        let plan = scheduler
            .plan(RefreshReason::OverlayClosed(rect), Duration::ZERO)
            .unwrap();
        assert_eq!(plan.kind, RefreshKind::FlashPartial);
        assert_eq!(plan.rect, Some(rect));
    }

    #[test]
    fn disabling_periodic_reader_refresh_does_not_disable_image_refresh() {
        let mut scheduler = RefreshScheduler::default();
        scheduler.set_reader_interval(0).unwrap();
        for _ in 0..30 {
            assert_eq!(
                scheduler
                    .plan(RefreshReason::ReaderTurn, Duration::ZERO)
                    .unwrap()
                    .kind,
                RefreshKind::Partial
            );
        }
        assert_eq!(
            scheduler
                .plan(
                    RefreshReason::ImageLoaded(RefreshRect::default()),
                    Duration::ZERO
                )
                .unwrap()
                .kind,
            RefreshKind::Full
        );
    }

    #[test]
    fn reader_geometry_replacement_is_full_and_restarts_the_reader_budget() {
        for interval in [0, 1, 6, 12] {
            let mut scheduler = RefreshScheduler::default();
            scheduler.set_reader_interval(interval).unwrap();
            if interval > 1 {
                for _ in 1..interval {
                    assert_eq!(
                        scheduler
                            .plan(RefreshReason::ReaderTurn, Duration::ZERO)
                            .unwrap()
                            .kind,
                        RefreshKind::Partial
                    );
                }
            }
            assert_eq!(
                scheduler.plan(RefreshReason::ReaderGeometry, Duration::ZERO),
                Some(RefreshPlan {
                    kind: RefreshKind::Full,
                    rect: None
                })
            );
            assert_eq!(
                scheduler
                    .plan(RefreshReason::ReaderTurn, Duration::ZERO)
                    .unwrap()
                    .kind,
                if interval == 1 {
                    RefreshKind::Full
                } else {
                    RefreshKind::Partial
                }
            );
        }
    }
}
