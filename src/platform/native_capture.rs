//! One read-only transaction for the launcher's native display snapshot.

use super::{DeviceProfile, PlatformError};
use std::time::Duration;

pub(crate) const CAPTURE_TIMEOUT: Duration = Duration::from_secs(2);
const RECORD_LIMIT: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PortraitMetadata {
    automatic: bool,
    rotation: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Query {
    Power,
    Mode,
    Holding,
}

trait CaptureSource {
    fn elapsed(&self) -> Duration;
    fn check_context(&mut self) -> Result<(), PlatformError>;
    fn query(&mut self, query: Query, remaining: Duration) -> Result<String, PlatformError>;
    fn metadata(&mut self, remaining: Duration) -> Result<PortraitMetadata, PlatformError>;
}

fn failure(message: &'static str) -> PlatformError {
    PlatformError::Operation(message.into())
}

fn timeout() -> PlatformError {
    failure("Native display capture timed out")
}

fn checkpoint(source: &mut impl CaptureSource) -> Result<Duration, PlatformError> {
    if source.elapsed() >= CAPTURE_TIMEOUT {
        return Err(timeout());
    }
    source.check_context()?;
    CAPTURE_TIMEOUT
        .checked_sub(source.elapsed())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(timeout)
}

/// Firmware values may have one final LF, but no other framing or control bytes.
fn record_text(raw: &str) -> Result<&str, PlatformError> {
    if raw.is_empty() || raw.len() > RECORD_LIMIT {
        return Err(failure("Native display value exceeded its record bounds"));
    }
    let value = raw.strip_suffix('\n').unwrap_or(raw);
    if value.is_empty() || !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
        return Err(failure("Native display value has invalid record framing"));
    }
    Ok(value)
}

fn remaining_budget(source: &impl CaptureSource) -> Result<Duration, PlatformError> {
    CAPTURE_TIMEOUT
        .checked_sub(source.elapsed())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(timeout)
}

fn read_query(source: &mut impl CaptureSource, query: Query) -> Result<String, PlatformError> {
    let remaining = remaining_budget(source)?;
    let raw = source.query(query, remaining)?;
    checkpoint(source)?;
    record_text(&raw)?;
    Ok(raw)
}

fn read_metadata(source: &mut impl CaptureSource) -> Result<PortraitMetadata, PlatformError> {
    let remaining = remaining_budget(source)?;
    let metadata = source.metadata(remaining)?;
    checkpoint(source)?;
    if metadata.rotation > 3 {
        return Err(failure("Native framebuffer rotation is not a quarter-turn value"));
    }
    Ok(metadata)
}

fn holding(profile: DeviceProfile, raw: &str) -> Result<&'static str, PlatformError> {
    match record_text(raw)? {
        "U" => Ok("U"),
        "D" => Ok("D"),
        "L" if profile == DeviceProfile::Scribe => Ok("U"),
        "R" if profile == DeviceProfile::Scribe => Ok("D"),
        _ => Err(failure("Native portrait holding direction is unknown")),
    }
}

fn capture_with(
    profile: DeviceProfile,
    source: &mut impl CaptureSource,
) -> Result<String, PlatformError> {
    checkpoint(source)?;
    let power = read_query(source, Query::Power)?;
    if record_text(&power)? != "active" {
        return Ok("not-active".into());
    }
    let mode = read_query(source, Query::Mode)?;
    let mode = match record_text(&mode)? {
        "Y8" => "Y8",
        "Y8INV" => "Y8INV",
        _ => return Err(failure("Native display mode is unknown")),
    };
    let first = read_metadata(source)?;
    let direction = if first.automatic {
        holding(profile, &read_query(source, Query::Holding)?)?
    } else {
        "FIXED"
    };
    if read_metadata(source)? != first {
        return Err(failure("Native framebuffer or accelerometer availability changed"));
    }
    if first.automatic && holding(profile, &read_query(source, Query::Holding)?)? != direction {
        return Err(failure("Native portrait holding direction changed"));
    }
    let power = read_query(source, Query::Power)?;
    if record_text(&power)? != "active" {
        return Ok("not-active".into());
    }
    Ok(format!("ready:{mode}:{direction}:{}", first.rotation))
}

#[cfg(all(feature = "kindle", target_os = "linux"))]
pub(super) fn capture(profile: DeviceProfile) -> Result<String, PlatformError> {
    system::capture(profile)
}

#[cfg(all(feature = "kindle", target_os = "linux"))]
pub(super) fn capture_startup(
    profile: DeviceProfile,
    permit: crate::native_presentation::StartupReadPermit,
) -> Result<String, PlatformError> {
    system::capture_startup(profile, permit)
}

#[cfg(all(feature = "kindle", target_os = "linux"))]
mod system {
    use super::*;
    use crate::native_presentation::{NativeReadPermit, StartupReadPermit};
    use crate::platform::{DeviceControl, native::NativeControl, validate_native_launch_approval};
    use crate::power_events::dbus_observer::DbusLipcClient;
    use std::time::Instant;

    fn context_error(error: anyhow::Error) -> PlatformError {
        PlatformError::Operation(format!("Invalid native-read context: {error:#}"))
    }

    pub(super) fn capture(profile: DeviceProfile) -> Result<String, PlatformError> {
        let started = Instant::now();
        validate_native_launch_approval(profile)?;
        let permit = NativeReadPermit::acquire().map_err(context_error)?;
        permit.recheck().map_err(context_error)?;
        capture_permitted(profile, started, None, || permit.recheck())
    }

    pub(super) fn capture_startup(
        profile: DeviceProfile,
        permit: StartupReadPermit,
    ) -> Result<String, PlatformError> {
        let started = Instant::now();
        validate_native_launch_approval(profile)?;
        permit.recheck().map_err(context_error)?;
        capture_permitted(profile, started, Some(permit.deadline()), || permit.recheck())
    }

    fn capture_permitted(
        profile: DeviceProfile,
        started: Instant,
        cutoff: Option<Instant>,
        recheck: impl Fn() -> anyhow::Result<()>,
    ) -> Result<String, PlatformError> {
        let deadline = effective_deadline(started, cutoff)?;
        let dbus = DbusLipcClient::connect_with_recheck(deadline, || recheck())
            .map_err(|error| PlatformError::Operation(format!("Connect native D-Bus LIPC client: {error:#}")))?;
        let mut source = NativeSource {
            profile,
            started,
            cutoff,
            recheck,
            dbus,
        };
        capture_with(profile, &mut source)
    }

    fn effective_deadline(started: Instant, cutoff: Option<Instant>) -> Result<Instant, PlatformError> {
        let deadline = started.checked_add(CAPTURE_TIMEOUT).ok_or_else(timeout)?;
        Ok(cutoff.map_or(deadline, |cutoff| deadline.min(cutoff)))
    }

    struct NativeSource<F> {
        profile: DeviceProfile,
        started: Instant,
        cutoff: Option<Instant>,
        recheck: F,
        dbus: DbusLipcClient,
    }

    impl<F: Fn() -> anyhow::Result<()>> CaptureSource for NativeSource<F> {
        fn elapsed(&self) -> Duration {
            self.started.elapsed()
        }

        fn check_context(&mut self) -> Result<(), PlatformError> {
            (self.recheck)().map_err(context_error)
        }

        fn query(&mut self, query: Query, _: Duration) -> Result<String, PlatformError> {
            let (service, property) = match query {
                Query::Power => ("com.lab126.powerd", "state"),
                Query::Mode => ("com.lab126.winmgr", "epdcMode"),
                Query::Holding => ("com.lab126.winmgr", "accelerometer"),
            };
            let deadline = effective_deadline(self.started, self.cutoff)?;
            self.dbus
                .get_string_property(service, property, deadline, || (self.recheck)())
                .map_err(|error| PlatformError::Operation(format!("Native D-Bus LIPC query failed: {error:#}")))
        }

        fn metadata(&mut self, _: Duration) -> Result<PortraitMetadata, PlatformError> {
            // NativeControl::new itself opens /dev/fb0. Authenticate again
            // before that first native I/O, not merely before the later probe.
            checkpoint(self)?;
            let native = NativeControl::new(self.profile)?;
            checkpoint(self)?;
            let observed = slint_backend_kindle::probe_native_framebuffer(native.native_viewport())?;
            checkpoint(self)?;
            let automatic = slint_backend_kindle::native_accelerometer_available()?;
            Ok(PortraitMetadata {
                automatic,
                rotation: observed.rotation,
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::{
            cell::Cell,
            io::Read,
            os::unix::net::UnixListener,
            thread,
        };

        #[test]
        fn dbus_lipc_connect_and_query_enforce_context_and_deadline_cancellation() {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("stall_bus");
            let listener = UnixListener::bind(&sock).unwrap();

            // Context failure precedes socket connect
            let err = DbusLipcClient::connect_path_with_recheck(
                &dir.path().join("nonexistent"),
                Instant::now() + Duration::from_secs(1),
                &mut || anyhow::bail!("Injected context failure before connect"),
            )
            .unwrap_err();
            assert!(format!("{err:#}").contains("context failure before connect"));

            // Expired deadline fails immediately
            let err = DbusLipcClient::connect_path_with_recheck(
                &sock,
                Instant::now(),
                &mut || Ok(()),
            )
            .unwrap_err();
            assert!(format!("{err:#}").contains("deadline"));

            // Active cancellation & timeout during stalled D-Bus reply
            let server = thread::spawn(move || {
                for _ in 0..2 {
                    let (mut conn, _) = listener.accept().unwrap();
                    let mut buf = [0u8; 256];
                    let _ = conn.read(&mut buf);
                    thread::sleep(Duration::from_millis(250));
                }
            });

            let checks = Cell::new(0);
            let started = Instant::now();
            let err = DbusLipcClient::connect_path_with_recheck(
                &sock,
                started + Duration::from_secs(1),
                &mut || {
                    checks.set(checks.get() + 1);
                    if checks.get() > 2 {
                        anyhow::bail!("Injected active-query cancellation");
                    }
                    Ok(())
                },
            )
            .unwrap_err();
            assert!(format!("{err:#}").contains("cancellation"));
            assert!(started.elapsed() < Duration::from_millis(200));

            let started = Instant::now();
            let err = DbusLipcClient::connect_path_with_recheck(
                &sock,
                started + Duration::from_millis(90),
                &mut || Ok(()),
            )
            .unwrap_err();
            assert!(format!("{err:#}").contains("timed out") || format!("{err:#}").contains("expired"));
            assert!(started.elapsed() < Duration::from_millis(250));
            server.join().unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Debug, Eq, PartialEq)]
    enum Read {
        Query(Query),
        Metadata,
    }

    struct Fixture {
        queries: VecDeque<(Query, String)>,
        metadata: VecDeque<PortraitMetadata>,
        reads: Vec<Read>,
        budgets: Vec<Duration>,
        elapsed: Duration,
        cost: Duration,
        cancel_after: Option<usize>,
        query_failure: Option<Query>,
    }

    impl Fixture {
        fn new(automatic: bool) -> Self {
            let mut queries = vec![(Query::Power, "active"), (Query::Mode, "Y8INV\n")];
            if automatic {
                queries.extend([(Query::Holding, "U\n"), (Query::Holding, "U")]);
            }
            queries.push((Query::Power, "active\n"));
            Self {
                queries: queries.into_iter().map(|(query, value)| (query, value.into())).collect(),
                metadata: vec![PortraitMetadata { automatic, rotation: 3 }; 2].into(),
                reads: Vec::new(),
                budgets: Vec::new(),
                elapsed: Duration::ZERO,
                cost: Duration::from_millis(5),
                cancel_after: None,
                query_failure: None,
            }
        }

        fn replace(&mut self, query: Query, index: usize, value: &str) {
            self.queries.iter_mut().filter(|(kind, _)| *kind == query)
                .nth(index).unwrap().1 = value.into();
        }
    }

    impl CaptureSource for Fixture {
        fn elapsed(&self) -> Duration { self.elapsed }

        fn check_context(&mut self) -> Result<(), PlatformError> {
            if self.cancel_after.is_some_and(|count| self.reads.len() >= count) {
                Err(failure("Injected native-read permission withdrawal"))
            } else {
                Ok(())
            }
        }

        fn query(&mut self, query: Query, remaining: Duration) -> Result<String, PlatformError> {
            self.reads.push(Read::Query(query));
            self.budgets.push(remaining);
            self.elapsed += self.cost;
            if self.query_failure == Some(query) {
                return Err(failure("Injected getter failure"));
            }
            let (expected, value) = self.queries.pop_front().unwrap();
            assert_eq!(query, expected);
            Ok(value)
        }

        fn metadata(&mut self, remaining: Duration) -> Result<PortraitMetadata, PlatformError> {
            self.reads.push(Read::Metadata);
            self.budgets.push(remaining);
            self.elapsed += self.cost;
            Ok(self.metadata.pop_front().unwrap())
        }
    }

    #[test]
    fn capture_preserves_the_original_sampling_order_and_one_deadline() {
        let mut fixture = Fixture::new(true);
        assert_eq!(capture_with(DeviceProfile::Scribe, &mut fixture).unwrap(), "ready:Y8INV:U:3");
        assert_eq!(fixture.reads, vec![
            Read::Query(Query::Power), Read::Query(Query::Mode), Read::Metadata,
            Read::Query(Query::Holding), Read::Metadata, Read::Query(Query::Holding),
            Read::Query(Query::Power),
        ]);
        assert!(fixture.budgets.windows(2).all(|pair| pair[0] > pair[1]));
    }

    #[test]
    fn fixed_devices_skip_holding_but_repeat_metadata_and_active_checks() {
        let mut fixture = Fixture::new(false);
        fixture.replace(Query::Mode, 0, "Y8");
        assert_eq!(capture_with(DeviceProfile::Paperwhite5, &mut fixture).unwrap(), "ready:Y8:FIXED:3");
        assert_eq!(fixture.reads, vec![
            Read::Query(Query::Power), Read::Query(Query::Mode), Read::Metadata,
            Read::Metadata, Read::Query(Query::Power),
        ]);
    }

    #[test]
    fn metadata_and_normalized_holding_must_remain_consistent() {
        for second in [
            PortraitMetadata { automatic: true, rotation: 1 },
            PortraitMetadata { automatic: false, rotation: 3 },
            PortraitMetadata { automatic: true, rotation: 4 },
        ] {
            let mut fixture = Fixture::new(true);
            fixture.metadata[1] = second;
            assert!(capture_with(DeviceProfile::Scribe, &mut fixture).is_err());
            assert_eq!(fixture.reads.len(), 5);
        }
        let mut fixture = Fixture::new(true);
        fixture.replace(Query::Holding, 1, "R");
        assert!(capture_with(DeviceProfile::Scribe, &mut fixture).is_err());
        assert_eq!(fixture.reads.len(), 6);
    }

    #[test]
    fn only_the_reviewed_scribe_profile_normalizes_lateral_values() {
        for (first, second, expected) in [("L", "U", "U"), ("D", "R\n", "D")] {
            let mut fixture = Fixture::new(true);
            fixture.replace(Query::Holding, 0, first);
            fixture.replace(Query::Holding, 1, second);
            assert_eq!(capture_with(DeviceProfile::Scribe, &mut fixture).unwrap(),
                format!("ready:Y8INV:{expected}:3"));
        }
        for profile in [DeviceProfile::Paperwhite5, DeviceProfile::Paperwhite6, DeviceProfile::Scribe2025] {
            for value in ["L", "R\n"] {
                let mut fixture = Fixture::new(true);
                fixture.replace(Query::Holding, 0, value);
                assert!(capture_with(profile, &mut fixture).is_err());
            }
        }
    }

    #[test]
    fn printable_non_active_power_is_distinct_from_malformed_power() {
        for value in ["screenSaver", "goingToScreenSaver\n", "pending dismissal", " "] {
            for index in 0..=1 {
                let mut fixture = Fixture::new(true);
                fixture.replace(Query::Power, index, value);
                assert_eq!(capture_with(DeviceProfile::Scribe, &mut fixture).unwrap(), "not-active");
                assert_eq!(fixture.reads.len(), if index == 0 { 1 } else { 7 });
            }
        }
    }

    #[test]
    fn command_records_reject_controls_trailing_garbage_unknown_values_and_overflow() {
        for value in ["", "\n", "active\r\n", "active\n\n", "active\0", "active\nextra", "\u{7f}", "\u{80}"] {
            let mut fixture = Fixture::new(true);
            fixture.replace(Query::Power, 0, value);
            assert!(capture_with(DeviceProfile::Scribe, &mut fixture).is_err(), "{value:?}");
            assert_eq!(fixture.reads.len(), 1);
        }
        for (query, values) in [
            (Query::Mode, vec!["Y8 extra", " Y8", "Y8\r\n", "Y8\n\n", "RGB", "Y8\0"]),
            (Query::Holding, vec!["U extra", " U", "U\r\n", "U\n\n", "U\nD", "D\0", ""]),
        ] {
            for value in values {
                let mut fixture = Fixture::new(true);
                fixture.replace(query, 0, value);
                assert!(capture_with(DeviceProfile::Scribe, &mut fixture).is_err(), "{value:?}");
            }
        }
        assert!(record_text(&"a".repeat(RECORD_LIMIT)).is_ok());
        assert!(record_text(&format!("{}\n", "a".repeat(RECORD_LIMIT - 1))).is_ok());
        for query in [Query::Power, Query::Mode, Query::Holding] {
            let mut fixture = Fixture::new(true);
            fixture.replace(query, 0, &"a".repeat(RECORD_LIMIT + 1));
            assert!(capture_with(DeviceProfile::Scribe, &mut fixture).is_err());
        }
    }

    #[test]
    fn context_failure_precedes_all_native_io_and_withdrawal_stops_the_transaction() {
        for count in 0..=7 {
            let mut fixture = Fixture::new(true);
            fixture.cancel_after = Some(count);
            assert!(capture_with(DeviceProfile::Scribe, &mut fixture).is_err());
            assert_eq!(fixture.reads.len(), count);
        }
    }

    #[test]
    fn an_expired_or_exhausted_total_deadline_never_admits_another_read() {
        let mut fixture = Fixture::new(true);
        fixture.elapsed = CAPTURE_TIMEOUT;
        assert!(capture_with(DeviceProfile::Scribe, &mut fixture).is_err());
        assert!(fixture.reads.is_empty());
        let mut fixture = Fixture::new(true);
        fixture.cost = Duration::from_millis(700);
        let error = capture_with(DeviceProfile::Scribe, &mut fixture).unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert_eq!(fixture.reads.len(), 3);
    }

    #[test]
    fn a_getter_error_is_preserved_without_retry_or_a_later_read() {
        for (query, reads) in [(Query::Power, 1), (Query::Mode, 2), (Query::Holding, 4)] {
            let mut fixture = Fixture::new(true);
            fixture.query_failure = Some(query);
            let error = capture_with(DeviceProfile::Scribe, &mut fixture).unwrap_err();
            assert!(error.to_string().contains("Injected getter failure"));
            assert_eq!(fixture.reads.len(), reads);
        }
    }
}
