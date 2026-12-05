//! Yield to the renderer before any synchronous sleep checkpoint work,
//! backed by `kindle_hw::sleep_runtime`.

pub(crate) use kindle_hw::sleep_runtime::{CoverProgress, SleepCoverRuntime};

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    use anyhow::bail;
    use kindle_hw::sleep_runtime::DEFAULT_COVER_PRESENTATION_TIMEOUT;

    use super::*;

    #[test]
    fn a_cover_must_yield_then_observe_its_own_completion_before_checkpoint_work() {
        let mut state = SleepCoverRuntime::default();
        let started = Instant::now();
        let completion_checks = Cell::new(0);
        let first = state.poll(Some(4), started, || Ok::<_, anyhow::Error>(37), |_| {
            completion_checks.set(completion_checks.get() + 1);
            Ok(true)
        }).unwrap();
        assert!(matches!(first, CoverProgress::Pending));
        assert_eq!(completion_checks.get(), 0);
        let waiting = state.poll(Some(4), started + Duration::from_millis(80),
            || panic!("The same cover must not be presented twice"), |token| {
                assert_eq!(token, 37);
                Ok::<_, anyhow::Error>(false)
            }).unwrap();
        assert!(matches!(waiting, CoverProgress::Pending));
        let ready = state.poll(Some(4), started + Duration::from_millis(160),
            || panic!("A completed cover must not be presented twice"), |token| {
                assert_eq!(token, 37);
                Ok::<_, anyhow::Error>(true)
            }).unwrap();
        assert!(matches!(ready, CoverProgress::Presented(elapsed) if elapsed == Duration::from_millis(160)));
    }

    #[test]
    fn a_new_request_never_accepts_the_old_token() {
        let mut state = SleepCoverRuntime::default();
        let now = Instant::now();
        state.poll(Some(1), now, || Ok::<_, anyhow::Error>(11), |_| unreachable!()).unwrap();
        let next = state.poll(Some(2), now, || Ok::<_, anyhow::Error>(22), |_| panic!("The old request cannot be acknowledged")).unwrap();
        assert!(matches!(next, CoverProgress::Pending));
        state.poll(Some(2), now, || unreachable!(), |token| { assert_eq!(token, 22); Ok::<_, anyhow::Error>(true) }).unwrap();
    }

    #[test]
    fn timeout_missing_intent_and_renderer_errors_return_without_cover_success() {
        let now = Instant::now();
        let mut state = SleepCoverRuntime::default();
        state.poll(Some(1), now, || Ok::<_, anyhow::Error>(1), |_| unreachable!()).unwrap();
        assert!(matches!(state.poll(Some(1), now + DEFAULT_COVER_PRESENTATION_TIMEOUT,
            || unreachable!(), |_| panic!("A timed-out cover cannot acknowledge late completion") as anyhow::Result<bool>).unwrap(), CoverProgress::Stock));
        assert!(!state.is_pending());
        state.poll(Some(2), now, || Ok::<_, anyhow::Error>(2), |_| unreachable!()).unwrap();
        assert!(matches!(state.poll(None, now, || unreachable!(), |_| unreachable!() as anyhow::Result<bool>).unwrap(), CoverProgress::Stock));
        state.poll(Some(3), now, || Ok::<_, anyhow::Error>(3), |_| unreachable!()).unwrap();
        assert!(state.poll(Some(3), now, || unreachable!(), |_| bail!("Injected update wait failure")).is_err());
        assert!(!state.is_pending());
        assert!(state.poll(Some(4), now, || bail!("Injected update request failure"), |_| unreachable!()).is_err());
        assert!(!state.is_pending());
    }
}
