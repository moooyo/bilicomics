//! Pure-Rust D-Bus 1.0 observer for Kindle `com.lab126.powerd` power events.
//!
//! Wraps `kindle_hw::dbus_powerd` to connect to the system bus socket
//! (`/var/run/dbus/system_bus_socket`, or `DBUS_SYSTEM_BUS_ADDRESS` in isolated
//! tests), synchronously register all five `AddMatch` rules, probe blanket
//! cover-sleep support, and expose pipelined read-only LIPC queries.

use std::{
    collections::VecDeque,
    os::fd::RawFd,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use kindle_hw::dbus_powerd::{
    DbusLipcClient as InnerLipcClient, PowerdObserver,
    system_bus_socket_path as inner_system_bus_socket_path,
};

use super::validate_native_power_record;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const BLANKET_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_QUEUED_EVENTS: usize = 64;
const POWER_INTERFACE: &str = "com.lab126.powerd";

pub(super) const POWER_EVENTS: [&str; 5] = [
    "goingToScreenSaver",
    "outOfScreenSaver",
    "exitingScreenSaver",
    "wakeupFromSuspend",
    "usbConfigured",
];

const POWER_MATCH_RULES: [&str; 5] = [
    "type='signal',interface='com.lab126.powerd',member='goingToScreenSaver'",
    "type='signal',interface='com.lab126.powerd',member='outOfScreenSaver'",
    "type='signal',interface='com.lab126.powerd',member='exitingScreenSaver'",
    "type='signal',interface='com.lab126.powerd',member='wakeupFromSuspend'",
    "type='signal',interface='com.lab126.powerd',member='usbConfigured'",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Readiness {
    Ok { cover_sleep: bool },
    Failed,
}

#[derive(Debug)]
pub(crate) struct DbusObserver {
    inner: PowerdObserver,
    queued: VecDeque<Vec<u8>>,
    cover_sleep_supported: bool,
}

impl DbusObserver {
    pub(super) fn connect_and_subscribe() -> Result<Self> {
        let path = system_bus_socket_path()?;
        Self::connect_path_with_timeout(&path, HANDSHAKE_TIMEOUT)
    }

    pub(super) fn connect_path_with_timeout(path: &Path, timeout: Duration) -> Result<Self> {
        let deadline = Instant::now() + timeout;
        let inner = PowerdObserver::connect_with_match_rules(
            Some(path),
            &POWER_MATCH_RULES,
            timeout,
        )
        .with_context(|| format!("Connect and subscribe to system D-Bus socket {}", path.display()))?;
        let mut observer = Self {
            inner,
            queued: VecDeque::new(),
            cover_sleep_supported: false,
        };
        let probe_deadline = deadline.min(Instant::now() + BLANKET_PROBE_TIMEOUT);
        observer.cover_sleep_supported = observer.inner.probe_blanket_cover_sleep_deadline(probe_deadline);
        observer.flush_inner_signals()?;
        Ok(observer)
    }

    /// Pipeline multiple read-only LIPC string property queries in a single
    /// write over the already-authenticated system D-Bus connection, matching
    /// replies out-of-order by `reply_serial` while retaining interleaved
    /// power signals.
    #[cfg(any(test, all(feature = "kindle", target_os = "linux")))]
    pub(crate) fn get_lipc_string_properties(
        &mut self,
        queries: &[(&str, &str)],
        deadline: Instant,
    ) -> Result<Vec<String>> {
        let result = self
            .inner
            .get_lipc_string_properties_batch_deadline(queries, deadline)
            .context("Native D-Bus LIPC query failed");
        self.flush_inner_signals()?;
        result
    }

    pub(super) fn cover_sleep_supported(&self) -> bool {
        self.cover_sleep_supported
    }

    pub(super) fn as_raw_fd(&self) -> RawFd {
        self.inner.raw_fd()
    }

    pub(super) fn pop_event(&mut self) -> Option<Vec<u8>> {
        self.queued.pop_front()
    }

    pub(super) fn has_queued_or_partial(&self) -> bool {
        !self.queued.is_empty() || self.inner.has_queued_or_partial()
    }

    /// Drain all immediately available bytes from the nonblocking D-Bus socket.
    /// Returns `Ok(true)` when the socket returned `WouldBlock` (drained),
    /// or `Err` on EOF or protocol failure.
    pub(super) fn drain_available(&mut self) -> Result<bool> {
        self.flush_inner_signals()?;
        if self.queued.len() >= MAX_QUEUED_EVENTS {
            return Ok(false);
        }
        loop {
            let drained = self
                .inner
                .drain_available()
                .context("Read system D-Bus stream")?;
            self.flush_inner_signals()?;
            if self.queued.len() >= MAX_QUEUED_EVENTS {
                return Ok(false);
            }
            if drained {
                return Ok(true);
            }
        }
    }

    fn flush_inner_signals(&mut self) -> Result<()> {
        while let Some(signal) = self.inner.pop_queued_signal() {
            if signal.interface != POWER_INTERFACE {
                continue;
            }
            if !POWER_EVENTS.contains(&signal.member.as_str()) {
                continue;
            }
            let mut record = Vec::with_capacity(signal.member.len() + 1);
            record.extend_from_slice(signal.member.as_bytes());
            record.push(b'\n');
            validate_native_power_record(&record)?;
            ensure!(self.queued.len() < MAX_QUEUED_EVENTS, "Power event queue overflowed");
            self.queued.push_back(record);
        }
        Ok(())
    }
}

/// Reusable pure-Rust D-Bus 1.0 client for synchronous Kindle LIPC string property reads.
#[derive(Debug)]
#[cfg_attr(not(feature = "kindle"), allow(dead_code))]
pub(crate) struct DbusLipcClient {
    inner: InnerLipcClient,
}

#[cfg_attr(not(feature = "kindle"), allow(dead_code))]
impl DbusLipcClient {
    pub(crate) fn connect(deadline: Instant) -> Result<Self> {
        let path = system_bus_socket_path()?;
        Self::connect_path(&path, deadline)
    }

    pub(crate) fn connect_path(path: &Path, deadline: Instant) -> Result<Self> {
        let inner = InnerLipcClient::connect_deadline(Some(path), deadline)
            .with_context(|| format!("Connect to system D-Bus socket {}", path.display()))?;
        Ok(Self { inner })
    }

    #[cfg(test)]
    pub(crate) fn get_string_property(
        &mut self,
        service: &str,
        property: &str,
        deadline: Instant,
    ) -> Result<String> {
        let mut results = self.get_string_properties(&[(service, property)], deadline)?;
        Ok(results.pop().expect("single LIPC query returns one result"))
    }

    pub(crate) fn get_string_properties(
        &mut self,
        queries: &[(&str, &str)],
        deadline: Instant,
    ) -> Result<Vec<String>> {
        self.inner
            .get_lipc_string_properties_batch_deadline(queries, deadline)
            .context("Native D-Bus LIPC query failed")
    }
}

/// Publish the observer readiness directory inside the launcher lock cwd.
pub(super) fn publish_readiness(
    generation: &str,
    token: &str,
    leader: &str,
    readiness: Readiness,
) -> Result<()> {
    ensure!(
        !leader.is_empty()
            && !leader.starts_with('0')
            && leader.bytes().all(|byte| byte.is_ascii_digit()),
        "Invalid power observer leader PID"
    );
    let suffix = match readiness {
        Readiness::Ok { cover_sleep: true } => "ok-cover",
        Readiness::Ok { cover_sleep: false } => "ok",
        Readiness::Failed => "failed",
    };
    let name = format!("observer-settled.{generation}.{token}.{leader}.{suffix}");
    std::fs::create_dir(&name).context("Publish power observer readiness")
}

/// Atomically publish a pre-takeover native display snapshot captured over the
/// observer's existing D-Bus connection before readiness is signalled.
#[cfg(all(feature = "kindle", target_os = "linux"))]
pub(super) fn publish_startup_capture(
    generation: &str,
    token: &str,
    leader: &str,
    record: &str,
) -> Result<()> {
    ensure!(
        !leader.is_empty()
            && !leader.starts_with('0')
            && leader.bytes().all(|byte| byte.is_ascii_digit()),
        "Invalid power observer leader PID"
    );
    let pending = format!("observer-startup-capture.{generation}.{token}.{leader}.pending");
    let final_name = format!("observer-startup-capture.{generation}.{token}.{leader}");
    std::fs::write(&pending, format!("{record}\n"))
        .context("Write startup native display snapshot")?;
    std::fs::rename(&pending, &final_name)
        .context("Publish startup native display snapshot")
}

pub(super) fn system_bus_socket_path() -> Result<PathBuf> {
    inner_system_bus_socket_path().context("Resolve system D-Bus socket path")
}

#[cfg(test)]
mod tests {
    use super::*;
    use kindle_hw::dbus_powerd::{
        BLANKET_SERVICE, is_cover_sleep_supported, parse_unix_bus_address,
    };
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::thread;

    const DBUS_INTERFACE: &str = "org.freedesktop.DBus";
    const MSG_METHOD_RETURN: u8 = 2;
    const MSG_ERROR: u8 = 3;
    const MSG_SIGNAL: u8 = 4;
    const FIELD_PATH: u8 = 1;
    const FIELD_INTERFACE: u8 = 2;
    const FIELD_MEMBER: u8 = 3;
    const FIELD_ERROR_NAME: u8 = 4;
    const FIELD_REPLY_SERIAL: u8 = 5;
    const FIELD_SIGNATURE: u8 = 8;

    fn align(value: usize, boundary: usize) -> usize {
        (value + (boundary - 1)) & !(boundary - 1)
    }

    fn pad_to(buf: &mut Vec<u8>, boundary: usize) {
        buf.resize(align(buf.len(), boundary), 0);
    }

    fn push_header_string_field(buf: &mut Vec<u8>, code: u8, type_char: u8, value: &str) {
        pad_to(buf, 8);
        buf.extend_from_slice(&[code, 1, type_char, 0]);
        pad_to(buf, 4);
        buf.extend_from_slice(&(value.len() as u32).to_le_bytes());
        buf.extend_from_slice(value.as_bytes());
        buf.push(0);
    }

    fn push_header_signature_field(buf: &mut Vec<u8>, signature: &str) {
        pad_to(buf, 8);
        buf.extend_from_slice(&[FIELD_SIGNATURE, 1, b'g', 0, signature.len() as u8]);
        buf.extend_from_slice(signature.as_bytes());
        buf.push(0);
    }

    fn encode_reply(msg_type: u8, reply_serial: u32, error_name: Option<&str>) -> Vec<u8> {
        let mut msg = vec![b'l', msg_type, 0, 1, 0, 0, 0, 0, 99, 0, 0, 0, 0, 0, 0, 0];
        pad_to(&mut msg, 8);
        msg.extend_from_slice(&[FIELD_REPLY_SERIAL, 1, b'u', 0]);
        msg.extend_from_slice(&reply_serial.to_le_bytes());
        if let Some(err) = error_name {
            push_header_string_field(&mut msg, FIELD_ERROR_NAME, b's', err);
        }
        let fields_len = (msg.len() - 16) as u32;
        msg[12..16].copy_from_slice(&fields_len.to_le_bytes());
        pad_to(&mut msg, 8);
        msg
    }

    fn encode_lipc_str_reply(reply_serial: u32, status: u32, value: Option<&str>, little_endian: bool) -> Vec<u8> {
        let mut body = Vec::new();
        if little_endian {
            body.extend_from_slice(&status.to_le_bytes());
            if let Some(text) = value {
                body.extend_from_slice(&(text.len() as u32).to_le_bytes());
                body.extend_from_slice(text.as_bytes());
                body.push(0);
            }
            let mut msg = vec![b'l', MSG_METHOD_RETURN, 0, 1, 0, 0, 0, 0, 99, 0, 0, 0, 0, 0, 0, 0];
            msg[4..8].copy_from_slice(&(body.len() as u32).to_le_bytes());
            pad_to(&mut msg, 8);
            msg.extend_from_slice(&[FIELD_REPLY_SERIAL, 1, b'u', 0]);
            msg.extend_from_slice(&reply_serial.to_le_bytes());
            push_header_signature_field(&mut msg, if value.is_some() { "us" } else { "u" });
            let fields_len = (msg.len() - 16) as u32;
            msg[12..16].copy_from_slice(&fields_len.to_le_bytes());
            pad_to(&mut msg, 8);
            msg.extend_from_slice(&body);
            msg
        } else {
            body.extend_from_slice(&status.to_be_bytes());
            if let Some(text) = value {
                body.extend_from_slice(&(text.len() as u32).to_be_bytes());
                body.extend_from_slice(text.as_bytes());
                body.push(0);
            }
            let mut msg = vec![b'B', MSG_METHOD_RETURN, 0, 1, 0, 0, 0, 0, 0, 0, 0, 99, 0, 0, 0, 0];
            msg[4..8].copy_from_slice(&(body.len() as u32).to_be_bytes());
            pad_to(&mut msg, 8);
            msg.extend_from_slice(&[FIELD_REPLY_SERIAL, 1, b'u', 0]);
            msg.extend_from_slice(&reply_serial.to_be_bytes());
            let sig = if value.is_some() { "us" } else { "u" };
            pad_to(&mut msg, 8);
            msg.extend_from_slice(&[FIELD_SIGNATURE, 1, b'g', 0, sig.len() as u8]);
            msg.extend_from_slice(sig.as_bytes());
            msg.push(0);
            let fields_len = (msg.len() - 16) as u32;
            msg[12..16].copy_from_slice(&fields_len.to_be_bytes());
            pad_to(&mut msg, 8);
            msg.extend_from_slice(&body);
            msg
        }
    }

    fn encode_signal(interface: &str, member: &str, little_endian: bool) -> Vec<u8> {
        if little_endian {
            let mut msg = vec![b'l', MSG_SIGNAL, 0, 1, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0];
            push_header_string_field(&mut msg, FIELD_PATH, b'o', "/default");
            push_header_string_field(&mut msg, FIELD_INTERFACE, b's', interface);
            push_header_string_field(&mut msg, FIELD_MEMBER, b's', member);
            let fields_len = (msg.len() - 16) as u32;
            msg[12..16].copy_from_slice(&fields_len.to_le_bytes());
            pad_to(&mut msg, 8);
            msg
        } else {
            let mut msg = vec![b'B', MSG_SIGNAL, 0, 1, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0];
            for (code, tc, val) in [(FIELD_PATH, b'o', "/default"), (FIELD_INTERFACE, b's', interface), (FIELD_MEMBER, b's', member)] {
                pad_to(&mut msg, 8);
                msg.extend_from_slice(&[code, 1, tc, 0]);
                msg.extend_from_slice(&(val.len() as u32).to_be_bytes());
                msg.extend_from_slice(val.as_bytes());
                msg.push(0);
            }
            let fields_len = (msg.len() - 16) as u32;
            msg[12..16].copy_from_slice(&fields_len.to_be_bytes());
            pad_to(&mut msg, 8);
            msg
        }
    }

    fn read_line(stream: &mut UnixStream) -> Vec<u8> {
        let mut out = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            stream.read_exact(&mut byte).unwrap();
            out.push(byte[0]);
            if out.ends_with(b"\r\n") {
                return out;
            }
        }
    }

    struct WireMsg {
        interface: Option<String>,
        member: Option<String>,
    }

    fn read_msg(stream: &mut UnixStream) -> (u32, WireMsg, Vec<u8>) {
        let mut hdr = [0u8; 16];
        stream.read_exact(&mut hdr).unwrap();
        let body_len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
        let serial = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let fields_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
        let fields_end = 16 + fields_len;
        let total = align(fields_end, 8) + body_len;
        let mut full = Vec::with_capacity(total);
        full.extend_from_slice(&hdr);
        full.resize(total, 0);
        stream.read_exact(&mut full[16..]).unwrap();

        let mut interface = None;
        let mut member = None;
        let mut pos = 16usize;
        while pos < fields_end {
            pos = align(pos, 8);
            let code = full[pos];
            let sig_len = full[pos + 1] as usize;
            let sig = &full[pos + 2..pos + 2 + sig_len];
            pos += 2 + sig_len + 1;
            match sig {
                b"s" | b"o" => {
                    pos = align(pos, 4);
                    let len = u32::from_le_bytes(full[pos..pos + 4].try_into().unwrap()) as usize;
                    pos += 4;
                    let text = std::str::from_utf8(&full[pos..pos + len]).unwrap().to_owned();
                    pos += len + 1;
                    if code == FIELD_INTERFACE {
                        interface = Some(text);
                    } else if code == FIELD_MEMBER {
                        member = Some(text);
                    }
                }
                b"g" => {
                    let len = full[pos] as usize;
                    pos += 1 + len + 1;
                }
                b"u" => {
                    pos = align(pos, 4) + 4;
                }
                other => panic!("unexpected test header field signature: {other:?}"),
            }
        }
        let body = full[align(fields_end, 8)..].to_vec();
        (serial, WireMsg { interface, member }, body)
    }

    fn wait_readable(fd: RawFd, deadline: Instant) {
        let now = Instant::now();
        assert!(now < deadline, "timed out waiting for D-Bus socket readability");
        let wait_ms = (deadline - now).as_millis().saturating_add(1).min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: pfd is valid stack storage for an open descriptor.
        let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
        assert!(rc > 0, "poll failed or timed out: rc={rc}");
    }

    #[test]
    fn subscribes_synchronously_and_preserves_interleaved_signals() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("system_bus_socket");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut nul = [0u8; 1];
            conn.read_exact(&mut nul).unwrap();
            assert_eq!(nul[0], 0);
            let auth = read_line(&mut conn);
            assert!(auth.starts_with(b"AUTH EXTERNAL "));
            conn.write_all(b"OK 0123456789abcdef0123456789abcdef\r\n").unwrap();
            assert_eq!(read_line(&mut conn), b"BEGIN\r\n");

            let (serial, hello, _) = read_msg(&mut conn);
            assert_eq!(serial, 1);
            assert_eq!(hello.member.as_deref(), Some("Hello"));
            conn.write_all(&encode_reply(MSG_METHOD_RETURN, 1, None)).unwrap();
            // Send unrelated NameAcquired signal right after Hello
            conn.write_all(&encode_signal(DBUS_INTERFACE, "NameAcquired", true)).unwrap();

            let mut rules = Vec::new();
            for expected_serial in 2u32..=6 {
                let (s, msg, body) = read_msg(&mut conn);
                assert_eq!(s, expected_serial);
                assert_eq!(msg.member.as_deref(), Some("AddMatch"));
                let str_len = u32::from_le_bytes(body[0..4].try_into().unwrap()) as usize;
                rules.push(String::from_utf8(body[4..4 + str_len].to_vec()).unwrap());
                if expected_serial == 4 {
                    // Interleave an early power signal mid-handshake!
                    conn.write_all(&encode_signal(POWER_INTERFACE, "goingToScreenSaver", true)).unwrap();
                }
                conn.write_all(&encode_reply(MSG_METHOD_RETURN, expected_serial, None)).unwrap();
            }
            assert_eq!(rules.len(), 5);
            for ev in POWER_EVENTS {
                assert!(rules.iter().any(|r| r == &format!("type='signal',interface='{POWER_INTERFACE}',member='{ev}'")));
            }
            // Expect the bundled blanket load probe on serial 7
            let (s7, blanket_msg, _) = read_msg(&mut conn);
            assert_eq!(s7, 7);
            assert_eq!(blanket_msg.interface.as_deref(), Some(BLANKET_SERVICE));
            assert_eq!(blanket_msg.member.as_deref(), Some("getloadStr"));
            conn.write_all(&encode_lipc_str_reply(7, 0, Some("screensaver langpicker"), true)).unwrap();
            // Also send a big-endian signal after handshake
            conn.write_all(&encode_signal(POWER_INTERFACE, "usbConfigured", false)).unwrap();
            conn.write_all(&encode_signal("com.lab126.other", "goingToScreenSaver", true)).unwrap();
            conn.write_all(&encode_signal(POWER_INTERFACE, "unknownEvent", true)).unwrap();
            thread::sleep(Duration::from_millis(50));
        });

        let mut obs = DbusObserver::connect_path_with_timeout(&sock, Duration::from_secs(2)).unwrap();
        assert!(obs.cover_sleep_supported());
        assert_eq!(obs.pop_event().as_deref(), Some(&b"goingToScreenSaver\n"[..]));
        // Poll briefly for the post-handshake big-endian signal
        let deadline = Instant::now() + Duration::from_secs(1);
        while obs.queued.is_empty() {
            wait_readable(obs.as_raw_fd(), deadline);
            let _ = obs.drain_available();
        }
        assert_eq!(obs.pop_event().as_deref(), Some(&b"usbConfigured\n"[..]));
        assert_eq!(obs.pop_event(), None);
        server.join().unwrap();
    }

    #[test]
    fn blanket_cover_probe_falls_back_cleanly_on_ads_error_or_timeout() {
        assert!(is_cover_sleep_supported("screensaver langpicker"));
        assert!(!is_cover_sleep_supported("screensaver ad_screensaver"));
        assert!(!is_cover_sleep_supported("   \n"));
        assert!(!is_cover_sleep_supported(""));
        assert!(!is_cover_sleep_supported(&"x".repeat(129)));

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("blanket_err_bus");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut nul = [0u8; 1];
            conn.read_exact(&mut nul).unwrap();
            let _ = read_line(&mut conn);
            conn.write_all(b"OK 11223344\r\n").unwrap();
            let _ = read_line(&mut conn);
            let _ = read_msg(&mut conn);
            conn.write_all(&encode_reply(MSG_METHOD_RETURN, 1, None)).unwrap();
            for s in 2u32..=6 {
                let _ = read_msg(&mut conn);
                conn.write_all(&encode_reply(MSG_METHOD_RETURN, s, None)).unwrap();
            }
            let (s7, _, _) = read_msg(&mut conn);
            assert_eq!(s7, 7);
            conn.write_all(&encode_reply(MSG_ERROR, 7, Some("org.freedesktop.DBus.Error.ServiceUnknown"))).unwrap();
        });
        let obs = DbusObserver::connect_path_with_timeout(&sock, Duration::from_secs(2)).unwrap();
        assert!(!obs.cover_sleep_supported());
        server.join().unwrap();
    }

    #[test]
    fn dbus_lipc_client_reuses_one_connection_and_enforces_bounds_and_recheck() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("lipc_bus");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut nul = [0u8; 1];
            conn.read_exact(&mut nul).unwrap();
            let _ = read_line(&mut conn);
            conn.write_all(b"OK aabbccdd\r\n").unwrap();
            let _ = read_line(&mut conn);

            let (s1, m1, _) = read_msg(&mut conn);
            assert_eq!((s1, m1.member.as_deref()), (1, Some("Hello")));
            conn.write_all(&encode_reply(MSG_METHOD_RETURN, 1, None)).unwrap();

            let (s2, m2, _) = read_msg(&mut conn);
            assert_eq!((s2, m2.interface.as_deref(), m2.member.as_deref()), (2, Some("com.lab126.powerd"), Some("getstateStr")));
            conn.write_all(&encode_lipc_str_reply(2, 0, Some("active"), true)).unwrap();

            let (s3, m3, _) = read_msg(&mut conn);
            assert_eq!((s3, m3.interface.as_deref(), m3.member.as_deref()), (3, Some("com.lab126.winmgr"), Some("getepdcModeStr")));
            // Exercise big-endian reply decoding too
            conn.write_all(&encode_lipc_str_reply(3, 0, Some("Y8INV"), false)).unwrap();

            let (s4, _, _) = read_msg(&mut conn);
            assert_eq!(s4, 4);
            // Non-zero LIPC status rejection
            conn.write_all(&encode_lipc_str_reply(4, 2, None, true)).unwrap();

            let (s5, _, _) = read_msg(&mut conn);
            assert_eq!(s5, 5);
            // Oversized >128B string rejection
            let big = "a".repeat(129);
            conn.write_all(&encode_lipc_str_reply(5, 0, Some(&big), true)).unwrap();
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut client = DbusLipcClient::connect_path(&sock, deadline).unwrap();
        assert_eq!(client.get_string_property("com.lab126.powerd", "state", deadline).unwrap(), "active");
        assert_eq!(client.get_string_property("com.lab126.winmgr", "epdcMode", deadline).unwrap(), "Y8INV");
        assert!(client.get_string_property("com.lab126.winmgr", "missing", deadline).is_err());
        assert!(client.get_string_property("com.lab126.winmgr", "oversize", deadline).is_err());
        server.join().unwrap();
    }

    #[test]
    fn rejects_add_match_error_and_handshake_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("err_bus");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut nul = [0u8; 1];
            conn.read_exact(&mut nul).unwrap();
            let _ = read_line(&mut conn);
            conn.write_all(b"OK deadbeef\r\n").unwrap();
            let _ = read_line(&mut conn);
            let _ = read_msg(&mut conn);
            conn.write_all(&encode_reply(MSG_METHOD_RETURN, 1, None)).unwrap();
            let _ = read_msg(&mut conn);
            conn.write_all(&encode_reply(MSG_ERROR, 2, Some("org.freedesktop.DBus.Error.AccessDenied"))).unwrap();
        });

        let err = DbusObserver::connect_path_with_timeout(&sock, Duration::from_secs(1)).unwrap_err();
        assert!(format!("{err:#}").contains("AddMatch"));
        server.join().unwrap();

        // Timeout case
        let stall_sock = dir.path().join("stall_bus");
        let stall_listener = UnixListener::bind(&stall_sock).unwrap();
        let stall = thread::spawn(move || {
            let (_conn, _) = stall_listener.accept().unwrap();
            thread::sleep(Duration::from_millis(400));
        });
        let err = DbusObserver::connect_path_with_timeout(&stall_sock, Duration::from_millis(120)).unwrap_err();
        assert!(format!("{err:#}").contains("timed out") || format!("{err:#}").contains("expired"));
        stall.join().unwrap();
    }

    #[test]
    fn observer_lipc_queries_reuse_connection_and_preserve_signals() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("observer_lipc_bus");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut nul = [0u8; 1];
            conn.read_exact(&mut nul).unwrap();
            let _ = read_line(&mut conn);
            conn.write_all(b"OK 99887766\r\n").unwrap();
            let _ = read_line(&mut conn);
            let _ = read_msg(&mut conn);
            conn.write_all(&encode_reply(MSG_METHOD_RETURN, 1, None)).unwrap();
            for s in 2u32..=6 {
                let _ = read_msg(&mut conn);
                conn.write_all(&encode_reply(MSG_METHOD_RETURN, s, None)).unwrap();
            }
            let (s7, _, _) = read_msg(&mut conn);
            assert_eq!(s7, 7);
            conn.write_all(&encode_lipc_str_reply(7, 0, Some("screensaver"), true)).unwrap();

            // Serials 8, 9, 10 sent pipelined in one batch; respond out-of-order
            // (10 -> signal -> 8 -> 9) to verify reply_serial matching.
            let (s8, m8, _) = read_msg(&mut conn);
            let (s9, m9, _) = read_msg(&mut conn);
            let (s10, m10, _) = read_msg(&mut conn);
            assert_eq!((s8, m8.interface.as_deref(), m8.member.as_deref()), (8, Some("com.lab126.powerd"), Some("getstateStr")));
            assert_eq!((s9, m9.interface.as_deref(), m9.member.as_deref()), (9, Some("com.lab126.winmgr"), Some("getepdcModeStr")));
            assert_eq!((s10, m10.interface.as_deref(), m10.member.as_deref()), (10, Some("com.lab126.winmgr"), Some("getaccelerometerStr")));
            conn.write_all(&encode_lipc_str_reply(10, 0, Some("U"), true)).unwrap();
            conn.write_all(&encode_signal(POWER_INTERFACE, "goingToScreenSaver", true)).unwrap();
            conn.write_all(&encode_lipc_str_reply(8, 0, Some("active"), true)).unwrap();
            conn.write_all(&encode_lipc_str_reply(9, 0, Some("Y8INV"), false)).unwrap();
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut obs = DbusObserver::connect_path_with_timeout(&sock, Duration::from_secs(2)).unwrap();
        assert!(obs.cover_sleep_supported());
        let values = obs
            .get_lipc_string_properties(
                &[
                    ("com.lab126.powerd", "state"),
                    ("com.lab126.winmgr", "epdcMode"),
                    ("com.lab126.winmgr", "accelerometer"),
                ],
                deadline,
            )
            .unwrap();
        assert_eq!(values, vec!["active", "Y8INV", "U"]);
        assert_eq!(obs.pop_event().as_deref(), Some(&b"goingToScreenSaver\n"[..]));
        assert_eq!(obs.pop_event(), None);
        server.join().unwrap();
    }

    #[test]
    fn parses_standard_unix_bus_address() {
        assert_eq!(
            parse_unix_bus_address("unix:path=/tmp/test%20bus.sock,guid=1234").unwrap(),
            PathBuf::from("/tmp/test bus.sock")
        );
        assert!(parse_unix_bus_address("tcp:host=127.0.0.1,port=1234").is_err());
        assert!(parse_unix_bus_address("unix:abstract=/tmp/foo").is_err());
    }
}
