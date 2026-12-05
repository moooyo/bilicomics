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
    fn query(&mut self, query: Query, remaining: Duration) -> Result<String, PlatformError>;
    fn metadata(&mut self, remaining: Duration) -> Result<PortraitMetadata, PlatformError>;
}

fn failure(message: &'static str) -> PlatformError {
    PlatformError::Operation(message.into())
}

fn timeout() -> PlatformError {
    failure("Native display capture timed out")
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
    remaining_budget(source)?;
    record_text(&raw)?;
    Ok(raw)
}

fn read_metadata(source: &mut impl CaptureSource) -> Result<PortraitMetadata, PlatformError> {
    let remaining = remaining_budget(source)?;
    let metadata = source.metadata(remaining)?;
    remaining_budget(source)?;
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
    remaining_budget(source)?;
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
    let metadata = read_metadata(source)?;
    let direction = if metadata.automatic {
        holding(profile, &read_query(source, Query::Holding)?)?
    } else {
        "FIXED"
    };
    Ok(format!("ready:{mode}:{direction}:{}", metadata.rotation))
}

#[cfg(all(feature = "kindle", target_os = "linux"))]
pub(super) fn capture(profile: DeviceProfile) -> Result<String, PlatformError> {
    system::capture(profile)
}

#[cfg(all(feature = "kindle", target_os = "linux"))]
pub(super) fn capture_with_observer(
    profile: DeviceProfile,
    observer: &mut crate::power_events::dbus_observer::DbusObserver,
) -> Result<String, PlatformError> {
    system::capture_with_observer(profile, observer)
}

#[cfg(all(feature = "kindle", target_os = "linux"))]
mod system {
    use super::*;
    use crate::platform::validate_native_launch_approval;
    use crate::power_events::dbus_observer::{DbusLipcClient, DbusObserver};
    use std::time::Instant;

    trait LipcQuery {
        fn get_string_properties(
            &mut self,
            queries: &[(&str, &str)],
            deadline: Instant,
        ) -> anyhow::Result<Vec<String>>;
    }

    impl LipcQuery for DbusLipcClient {
        fn get_string_properties(
            &mut self,
            queries: &[(&str, &str)],
            deadline: Instant,
        ) -> anyhow::Result<Vec<String>> {
            DbusLipcClient::get_string_properties(self, queries, deadline)
        }
    }

    impl LipcQuery for DbusObserver {
        fn get_string_properties(
            &mut self,
            queries: &[(&str, &str)],
            deadline: Instant,
        ) -> anyhow::Result<Vec<String>> {
            DbusObserver::get_lipc_string_properties(self, queries, deadline)
        }
    }

    pub(super) fn capture(profile: DeviceProfile) -> Result<String, PlatformError> {
        let started = Instant::now();
        validate_native_launch_approval(profile)?;
        let deadline = started.checked_add(CAPTURE_TIMEOUT).ok_or_else(timeout)?;
        let mut dbus = DbusLipcClient::connect(deadline)
            .map_err(|error| PlatformError::Operation(format!("Connect native D-Bus LIPC client: {error:#}")))?;
        capture_pipelined(profile, started, deadline, &mut dbus)
    }

    pub(super) fn capture_with_observer(
        profile: DeviceProfile,
        observer: &mut DbusObserver,
    ) -> Result<String, PlatformError> {
        let started = Instant::now();
        validate_native_launch_approval(profile)?;
        let deadline = started.checked_add(CAPTURE_TIMEOUT).ok_or_else(timeout)?;
        capture_pipelined(profile, started, deadline, observer)
    }

    /// Probe local framebuffer/accelerometer metadata first, then pipeline all
    /// required read-only LIPC queries in one D-Bus round-trip and feed the
    /// collected responses through the exact `capture_with` validator.
    fn capture_pipelined<Q: LipcQuery>(
        profile: DeviceProfile,
        started: Instant,
        deadline: Instant,
        dbus: &mut Q,
    ) -> Result<String, PlatformError> {
        let observed = slint_backend_kindle::probe_native_framebuffer(
            Some(profile.native_framebuffer_size()),
        )?;
        let automatic = slint_backend_kindle::native_accelerometer_available()?;
        let metadata = PortraitMetadata {
            automatic,
            rotation: observed.rotation,
        };
        let queries: &[(&str, &str)] = if automatic {
            &[
                ("com.lab126.powerd", "state"),
                ("com.lab126.winmgr", "epdcMode"),
                ("com.lab126.winmgr", "accelerometer"),
            ]
        } else {
            &[
                ("com.lab126.powerd", "state"),
                ("com.lab126.winmgr", "epdcMode"),
            ]
        };
        let mut replies = dbus
            .get_string_properties(queries, deadline)
            .map_err(|error| PlatformError::Operation(format!("Native D-Bus LIPC query failed: {error:#}")))?;
        let holding_reply = if automatic { replies.pop() } else { None };
        let mode_reply = replies.pop().ok_or_else(|| failure("Missing native display mode reply"))?;
        let power_reply = replies.pop().ok_or_else(|| failure("Missing native power state reply"))?;
        let mut source = PipelinedSource {
            started,
            metadata,
            power: Some(power_reply),
            mode: Some(mode_reply),
            holding: holding_reply,
        };
        capture_with(profile, &mut source)
    }

    struct PipelinedSource {
        started: Instant,
        metadata: PortraitMetadata,
        power: Option<String>,
        mode: Option<String>,
        holding: Option<String>,
    }

    impl CaptureSource for PipelinedSource {
        fn elapsed(&self) -> Duration {
            self.started.elapsed()
        }

        fn query(&mut self, query: Query, _: Duration) -> Result<String, PlatformError> {
            let value = match query {
                Query::Power => self.power.take(),
                Query::Mode => self.mode.take(),
                Query::Holding => self.holding.take(),
            };
            value.ok_or_else(|| failure("Unexpected native D-Bus LIPC query"))
        }

        fn metadata(&mut self, _: Duration) -> Result<PortraitMetadata, PlatformError> {
            Ok(self.metadata)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::{
            io::Read,
            os::unix::net::UnixListener,
            thread,
        };

        #[test]
        fn dbus_lipc_connect_enforces_deadline() {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("stall_bus");
            let listener = UnixListener::bind(&sock).unwrap();

            // Expired deadline fails immediately
            let err = DbusLipcClient::connect_path(&sock, Instant::now()).unwrap_err();
            assert!(format!("{err:#}").contains("deadline"));

            // Timeout during stalled D-Bus reply
            let server = thread::spawn(move || {
                let (mut conn, _) = listener.accept().unwrap();
                let mut buf = [0u8; 256];
                let _ = conn.read(&mut buf);
                thread::sleep(Duration::from_millis(250));
            });

            let started = Instant::now();
            let err = DbusLipcClient::connect_path(
                &sock,
                started + Duration::from_millis(90),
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
        query_failure: Option<Query>,
    }

    impl Fixture {
        fn new(automatic: bool) -> Self {
            let mut queries = vec![(Query::Power, "active"), (Query::Mode, "Y8INV\n")];
            if automatic {
                queries.push((Query::Holding, "U\n"));
            }
            Self {
                queries: queries.into_iter().map(|(query, value)| (query, value.into())).collect(),
                metadata: vec![PortraitMetadata { automatic, rotation: 3 }].into(),
                reads: Vec::new(),
                budgets: Vec::new(),
                elapsed: Duration::ZERO,
                cost: Duration::from_millis(5),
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
    fn capture_samples_each_property_once_under_one_deadline() {
        let mut fixture = Fixture::new(true);
        assert_eq!(capture_with(DeviceProfile::Scribe, &mut fixture).unwrap(), "ready:Y8INV:U:3");
        assert_eq!(fixture.reads, vec![
            Read::Query(Query::Power), Read::Query(Query::Mode), Read::Metadata,
            Read::Query(Query::Holding),
        ]);
        assert!(fixture.budgets.windows(2).all(|pair| pair[0] > pair[1]));
    }

    #[test]
    fn fixed_devices_skip_holding_query() {
        let mut fixture = Fixture::new(false);
        fixture.replace(Query::Mode, 0, "Y8");
        assert_eq!(capture_with(DeviceProfile::Paperwhite5, &mut fixture).unwrap(), "ready:Y8:FIXED:3");
        assert_eq!(fixture.reads, vec![
            Read::Query(Query::Power), Read::Query(Query::Mode), Read::Metadata,
        ]);
    }

    #[test]
    fn invalid_rotation_metadata_is_rejected() {
        let mut fixture = Fixture::new(true);
        fixture.metadata[0] = PortraitMetadata { automatic: true, rotation: 4 };
        assert!(capture_with(DeviceProfile::Scribe, &mut fixture).is_err());
        assert_eq!(fixture.reads.len(), 3);
    }

    #[test]
    fn only_the_reviewed_scribe_profile_normalizes_lateral_values() {
        for (raw, expected) in [("L", "U"), ("R\n", "D")] {
            let mut fixture = Fixture::new(true);
            fixture.replace(Query::Holding, 0, raw);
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
            let mut fixture = Fixture::new(true);
            fixture.replace(Query::Power, 0, value);
            assert_eq!(capture_with(DeviceProfile::Scribe, &mut fixture).unwrap(), "not-active");
            assert_eq!(fixture.reads.len(), 1);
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
