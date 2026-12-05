//! Pure-Rust D-Bus 1.0 observer for Kindle `com.lab126.powerd` power events.
//!
//! Connects directly to the system bus socket (`/var/run/dbus/system_bus_socket`,
//! or `DBUS_SYSTEM_BUS_ADDRESS` in isolated tests), completes SASL `AUTH EXTERNAL`
//! and `org.freedesktop.DBus.Hello`, synchronously registers all five `AddMatch`
//! rules and waits for every `METHOD_RETURN` before declaring readiness.

use std::{
    collections::VecDeque,
    io::{ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};

use super::validate_native_power_record;

const DEFAULT_SYSTEM_BUS_SOCKET: &str = "/var/run/dbus/system_bus_socket";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_SASL_LINE_BYTES: usize = 256;
const MAX_DBUS_MESSAGE_BYTES: usize = 64 * 1024;
const MAX_QUEUED_EVENTS: usize = 64;

const DBUS_SERVICE: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_INTERFACE: &str = "org.freedesktop.DBus";
const POWER_INTERFACE: &str = "com.lab126.powerd";
const BLANKET_SERVICE: &str = "com.lab126.blanket";
const LIPC_DEFAULT_PATH: &str = "/default";
const BLANKET_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const LIPC_MAX_STRING_BYTES: usize = 128;

const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;
const MSG_SIGNAL: u8 = 4;

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR_NAME: u8 = 4;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SIGNATURE: u8 = 8;

pub(super) const POWER_EVENTS: [&str; 5] = [
    "goingToScreenSaver",
    "outOfScreenSaver",
    "exitingScreenSaver",
    "wakeupFromSuspend",
    "usbConfigured",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Readiness {
    Ok { cover_sleep: bool },
    Failed,
}

#[derive(Debug, PartialEq, Eq)]
struct DbusMessage {
    little_endian: bool,
    msg_type: u8,
    interface: Option<String>,
    member: Option<String>,
    error_name: Option<String>,
    reply_serial: Option<u32>,
    body: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct DbusObserver {
    stream: UnixStream,
    read_buf: Vec<u8>,
    queued: VecDeque<Vec<u8>>,
    cover_sleep_supported: bool,
    next_serial: u32,
}

impl DbusObserver {
    pub(super) fn connect_and_subscribe() -> Result<Self> {
        let path = system_bus_socket_path()?;
        Self::connect_path_with_timeout(&path, HANDSHAKE_TIMEOUT)
    }

    pub(super) fn connect_path_with_timeout(path: &Path, timeout: Duration) -> Result<Self> {
        let deadline = Instant::now() + timeout;
        let stream = UnixStream::connect(path)
            .with_context(|| format!("Connect to system D-Bus socket {}", path.display()))?;
        stream.set_nonblocking(true).context("Configure nonblocking D-Bus socket")?;
        let mut observer = Self {
            stream,
            read_buf: Vec::with_capacity(4096),
            queued: VecDeque::new(),
            cover_sleep_supported: false,
            next_serial: 8,
        };
        observer.authenticate_external(deadline)?;
        observer.subscribe_power_events(deadline)?;
        observer.cover_sleep_supported = observer.probe_blanket_cover_support(deadline)?;
        Ok(observer)
    }

    /// Execute one LIPC string property query over the already-authenticated
    /// system D-Bus connection while retaining any interleaved power signals.
    #[cfg(any(test, all(feature = "kindle", target_os = "linux")))]
    pub(crate) fn get_lipc_string_property(
        &mut self,
        service: &str,
        property: &str,
        deadline: Instant,
    ) -> Result<String> {
        let mut results = self.get_lipc_string_properties(&[(service, property)], deadline)?;
        Ok(results.pop().expect("single LIPC query returns one result"))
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
        if queries.is_empty() {
            return Ok(Vec::new());
        }
        ensure!(Instant::now() < deadline, "Native D-Bus LIPC query timed out");
        let base_serial = self.next_serial;
        let end_serial = base_serial
            .checked_add(queries.len() as u32)
            .context("D-Bus serial overflow")?;
        self.next_serial = end_serial;
        let mut batch = Vec::with_capacity(queries.len() * 128);
        for (offset, (service, property)) in queries.iter().enumerate() {
            let serial = base_serial + offset as u32;
            let member = format!("get{property}Str");
            batch.extend_from_slice(&encode_method_call(
                serial,
                service,
                LIPC_DEFAULT_PATH,
                service,
                &member,
                None,
            ));
        }
        self.write_all_until(&batch, deadline)
            .context("Send pipelined D-Bus LIPC queries")?;
        let mut results: Vec<Option<String>> = vec![None; queries.len()];
        let mut remaining = queries.len();
        while remaining > 0 {
            let message = self.read_message_until(deadline)?;
            match (message.msg_type, message.reply_serial) {
                (MSG_METHOD_RETURN, Some(s)) if s >= base_serial && s < end_serial => {
                    let index = (s - base_serial) as usize;
                    if results[index].is_none() {
                        results[index] = Some(decode_lipc_string_reply(&message, LIPC_MAX_STRING_BYTES)?);
                        remaining -= 1;
                    }
                }
                (MSG_ERROR, Some(s)) if s >= base_serial && s < end_serial => {
                    let index = (s - base_serial) as usize;
                    let (service, property) = queries[index];
                    self.extract_signals()?;
                    bail!(
                        "D-Bus LIPC {service}.{property} error: {}",
                        message.error_name.as_deref().unwrap_or("unknown")
                    );
                }
                (MSG_SIGNAL, _) => self.accept_signal(&message)?,
                _ => {}
            }
        }
        self.extract_signals()?;
        Ok(results.into_iter().map(|value| value.expect("all pipelined replies matched")).collect())
    }

    pub(super) fn cover_sleep_supported(&self) -> bool {
        self.cover_sleep_supported
    }

    pub(super) fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    pub(super) fn pop_event(&mut self) -> Option<Vec<u8>> {
        self.queued.pop_front()
    }

    pub(super) fn has_queued_or_partial(&self) -> bool {
        !self.queued.is_empty() || !self.read_buf.is_empty()
    }

    /// Drain all immediately available bytes from the nonblocking D-Bus socket.
    /// Returns `Ok(true)` when the socket returned `WouldBlock` (drained),
    /// or `Err` on EOF or protocol failure.
    pub(super) fn drain_available(&mut self) -> Result<bool> {
        let mut chunk = [0u8; 4096];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => bail!("System D-Bus connection closed unexpectedly"),
                Ok(count) => {
                    ensure!(
                        self.read_buf.len().saturating_add(count) <= MAX_DBUS_MESSAGE_BYTES * 2,
                        "System D-Bus receive buffer exceeded bounds"
                    );
                    self.read_buf.extend_from_slice(&chunk[..count]);
                    self.extract_signals()?;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    self.extract_signals()?;
                    return Ok(true);
                }
                Err(error) => return Err(error).context("Read system D-Bus stream"),
            }
            if self.queued.len() >= MAX_QUEUED_EVENTS {
                return Ok(false);
            }
        }
    }

    fn extract_signals(&mut self) -> Result<()> {
        while let Some(message) = try_decode_message(&mut self.read_buf)? {
            self.accept_signal(&message)?;
        }
        Ok(())
    }

    fn accept_signal(&mut self, message: &DbusMessage) -> Result<()> {
        if message.msg_type != MSG_SIGNAL {
            return Ok(());
        }
        if message.interface.as_deref() != Some(POWER_INTERFACE) {
            return Ok(());
        }
        let Some(member) = message.member.as_deref() else {
            return Ok(());
        };
        if !POWER_EVENTS.contains(&member) {
            return Ok(());
        }
        let mut record = Vec::with_capacity(member.len() + 1);
        record.extend_from_slice(member.as_bytes());
        record.push(b'\n');
        validate_native_power_record(&record)?;
        ensure!(self.queued.len() < MAX_QUEUED_EVENTS, "Power event queue overflowed");
        self.queued.push_back(record);
        Ok(())
    }

    fn authenticate_external(&mut self, deadline: Instant) -> Result<()> {
        // SAFETY: geteuid has no preconditions and always succeeds.
        let uid = unsafe { libc::geteuid() };
        let hex_uid = encode_hex(uid.to_string().as_bytes());
        let auth = format!("\0AUTH EXTERNAL {hex_uid}\r\n");
        self.write_all_until(auth.as_bytes(), deadline)
            .context("Send D-Bus SASL AUTH EXTERNAL")?;
        let line = self.read_sasl_line_until(deadline)?;
        let Some(guid) = line.strip_prefix(b"OK ") else {
            bail!("D-Bus SASL AUTH EXTERNAL rejected");
        };
        ensure!(
            !guid.is_empty() && guid.iter().all(|byte| byte.is_ascii_hexdigit()),
            "D-Bus SASL OK line has invalid GUID"
        );
        self.write_all_until(b"BEGIN\r\n", deadline)
            .context("Send D-Bus SASL BEGIN")?;
        Ok(())
    }

    fn subscribe_power_events(&mut self, deadline: Instant) -> Result<()> {
        let hello = encode_method_call(1, DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE, "Hello", None);
        self.write_all_until(&hello, deadline).context("Send D-Bus Hello")?;
        let mut hello_acked = false;
        while !hello_acked {
            let message = self.read_message_until(deadline)?;
            match (message.msg_type, message.reply_serial) {
                (MSG_METHOD_RETURN, Some(1)) => hello_acked = true,
                (MSG_ERROR, Some(1)) => {
                    bail!(
                        "D-Bus Hello failed: {}",
                        message.error_name.as_deref().unwrap_or("unknown")
                    );
                }
                (MSG_SIGNAL, _) => self.accept_signal(&message)?,
                _ => {}
            }
        }

        // Pipeline all five AddMatch calls, then block until every METHOD_RETURN arrives.
        let mut batch = Vec::new();
        for (index, event) in POWER_EVENTS.iter().enumerate() {
            let serial = (index as u32) + 2;
            let rule = format!("type='signal',interface='{POWER_INTERFACE}',member='{event}'");
            batch.extend_from_slice(&encode_method_call(
                serial,
                DBUS_SERVICE,
                DBUS_PATH,
                DBUS_INTERFACE,
                "AddMatch",
                Some(&rule),
            ));
        }
        self.write_all_until(&batch, deadline)
            .context("Send D-Bus AddMatch subscriptions")?;

        let mut pending = [true; POWER_EVENTS.len()];
        while pending.iter().any(|waiting| *waiting) {
            let message = self.read_message_until(deadline)?;
            match (message.msg_type, message.reply_serial) {
                (MSG_METHOD_RETURN, Some(serial)) if (2..=6).contains(&serial) => {
                    pending[(serial - 2) as usize] = false;
                }
                (MSG_ERROR, Some(serial)) if (2..=6).contains(&serial) => {
                    bail!(
                        "D-Bus AddMatch {} failed: {}",
                        POWER_EVENTS[(serial - 2) as usize],
                        message.error_name.as_deref().unwrap_or("unknown")
                    );
                }
                (MSG_SIGNAL, _) => self.accept_signal(&message)?,
                _ => {}
            }
        }
        self.extract_signals()?;
        Ok(())
    }

    /// Best-effort single-round-trip LIPC `com.lab126.blanket load` query over
    /// the already-authenticated D-Bus connection. Interleaved power signals
    /// remain queued; any timeout, error, or invalid response falls back to
    /// stock sleep (`Ok(false)`) without failing observer startup.
    fn probe_blanket_cover_support(&mut self, handshake_deadline: Instant) -> Result<bool> {
        let probe_deadline = handshake_deadline.min(Instant::now() + BLANKET_PROBE_TIMEOUT);
        if Instant::now() >= probe_deadline {
            return Ok(false);
        }
        let serial = 7u32;
        let call = encode_method_call(
            serial,
            BLANKET_SERVICE,
            LIPC_DEFAULT_PATH,
            BLANKET_SERVICE,
            "getloadStr",
            None,
        );
        if self.write_all_until(&call, probe_deadline).is_err() {
            return Ok(false);
        }
        loop {
            let message = match self.read_message_until(probe_deadline) {
                Ok(message) => message,
                Err(_) => return Ok(false),
            };
            match (message.msg_type, message.reply_serial) {
                (MSG_METHOD_RETURN, Some(s)) if s == serial => {
                    let supported = decode_lipc_string_reply(&message, LIPC_MAX_STRING_BYTES)
                        .map(|value| is_cover_sleep_supported(&value))
                        .unwrap_or(false);
                    self.extract_signals()?;
                    return Ok(supported);
                }
                (MSG_ERROR, Some(s)) if s == serial => {
                    self.extract_signals()?;
                    return Ok(false);
                }
                (MSG_SIGNAL, _) => self.accept_signal(&message)?,
                _ => {}
            }
        }
    }

    fn write_all_until(&mut self, mut bytes: &[u8], deadline: Instant) -> Result<()> {
        while !bytes.is_empty() {
            match self.stream.write(bytes) {
                Ok(0) => bail!("System D-Bus socket closed during write"),
                Ok(written) => bytes = &bytes[written..],
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    poll_single(self.stream.as_raw_fd(), libc::POLLOUT, deadline)?;
                }
                Err(error) => return Err(error).context("Write to system D-Bus socket"),
            }
        }
        Ok(())
    }

    fn read_sasl_line_until(&mut self, deadline: Instant) -> Result<Vec<u8>> {
        let mut chunk = [0u8; 256];
        loop {
            if let Some(pos) = self.read_buf.windows(2).position(|window| window == b"\r\n") {
                ensure!(pos <= MAX_SASL_LINE_BYTES, "D-Bus SASL line exceeded bounds");
                let line = self.read_buf[..pos].to_vec();
                self.read_buf.drain(..pos + 2);
                return Ok(line);
            }
            ensure!(self.read_buf.len() <= MAX_SASL_LINE_BYTES, "D-Bus SASL line exceeded bounds");
            match self.stream.read(&mut chunk) {
                Ok(0) => bail!("System D-Bus closed during SASL authentication"),
                Ok(count) => self.read_buf.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    poll_single(self.stream.as_raw_fd(), libc::POLLIN, deadline)?;
                }
                Err(error) => return Err(error).context("Read D-Bus SASL response"),
            }
        }
    }

    fn read_message_until(&mut self, deadline: Instant) -> Result<DbusMessage> {
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(message) = try_decode_message(&mut self.read_buf)? {
                return Ok(message);
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => bail!("System D-Bus closed during handshake"),
                Ok(count) => {
                    ensure!(
                        self.read_buf.len().saturating_add(count) <= MAX_DBUS_MESSAGE_BYTES * 2,
                        "System D-Bus handshake buffer exceeded bounds"
                    );
                    self.read_buf.extend_from_slice(&chunk[..count]);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    poll_single(self.stream.as_raw_fd(), libc::POLLIN, deadline)?;
                }
                Err(error) => return Err(error).context("Read system D-Bus handshake message"),
            }
        }
    }
}

/// Reusable pure-Rust D-Bus 1.0 client for synchronous Kindle LIPC string property reads.
#[derive(Debug)]
#[cfg_attr(not(feature = "kindle"), allow(dead_code))]
pub(crate) struct DbusLipcClient {
    stream: UnixStream,
    read_buf: Vec<u8>,
    next_serial: u32,
}

#[cfg_attr(not(feature = "kindle"), allow(dead_code))]
impl DbusLipcClient {
    pub(crate) fn connect(deadline: Instant) -> Result<Self> {
        let path = system_bus_socket_path()?;
        Self::connect_path(&path, deadline)
    }

    pub(crate) fn connect_path(path: &Path, deadline: Instant) -> Result<Self> {
        ensure!(Instant::now() < deadline, "System D-Bus connection deadline expired");
        let stream = UnixStream::connect(path)
            .with_context(|| format!("Connect to system D-Bus socket {}", path.display()))?;
        stream.set_nonblocking(true).context("Configure nonblocking D-Bus socket")?;
        let mut client = Self {
            stream,
            read_buf: Vec::with_capacity(1024),
            next_serial: 1,
        };
        client.authenticate_external(deadline)?;
        client.hello(deadline)?;
        Ok(client)
    }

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
        if queries.is_empty() {
            return Ok(Vec::new());
        }
        ensure!(Instant::now() < deadline, "Native D-Bus LIPC query timed out");
        let base_serial = self.next_serial;
        let end_serial = base_serial
            .checked_add(queries.len() as u32)
            .context("D-Bus serial overflow")?;
        self.next_serial = end_serial;
        let mut batch = Vec::with_capacity(queries.len() * 128);
        for (offset, (service, property)) in queries.iter().enumerate() {
            let serial = base_serial + offset as u32;
            let member = format!("get{property}Str");
            batch.extend_from_slice(&encode_method_call(
                serial,
                service,
                LIPC_DEFAULT_PATH,
                service,
                &member,
                None,
            ));
        }
        self.write_all_until(&batch, deadline)
            .context("Send pipelined D-Bus LIPC queries")?;
        let mut results: Vec<Option<String>> = vec![None; queries.len()];
        let mut remaining = queries.len();
        while remaining > 0 {
            let message = self.read_message_until(deadline)?;
            match (message.msg_type, message.reply_serial) {
                (MSG_METHOD_RETURN, Some(s)) if s >= base_serial && s < end_serial => {
                    let index = (s - base_serial) as usize;
                    if results[index].is_none() {
                        results[index] = Some(decode_lipc_string_reply(&message, LIPC_MAX_STRING_BYTES)?);
                        remaining -= 1;
                    }
                }
                (MSG_ERROR, Some(s)) if s >= base_serial && s < end_serial => {
                    let index = (s - base_serial) as usize;
                    let (service, property) = queries[index];
                    bail!(
                        "D-Bus LIPC {service}.{property} error: {}",
                        message.error_name.as_deref().unwrap_or("unknown")
                    );
                }
                _ => {}
            }
        }
        Ok(results.into_iter().map(|value| value.expect("all pipelined replies matched")).collect())
    }

    fn authenticate_external(&mut self, deadline: Instant) -> Result<()> {
        // SAFETY: geteuid has no preconditions and always succeeds.
        let uid = unsafe { libc::geteuid() };
        let hex_uid = encode_hex(uid.to_string().as_bytes());
        let auth = format!("\0AUTH EXTERNAL {hex_uid}\r\n");
        self.write_all_until(auth.as_bytes(), deadline)
            .context("Send D-Bus SASL AUTH EXTERNAL")?;
        let line = self.read_sasl_line_until(deadline)?;
        let Some(guid) = line.strip_prefix(b"OK ") else {
            bail!("D-Bus SASL AUTH EXTERNAL rejected");
        };
        ensure!(
            !guid.is_empty() && guid.iter().all(|byte| byte.is_ascii_hexdigit()),
            "D-Bus SASL OK line has invalid GUID"
        );
        self.write_all_until(b"BEGIN\r\n", deadline)
            .context("Send D-Bus SASL BEGIN")?;
        Ok(())
    }

    fn hello(&mut self, deadline: Instant) -> Result<()> {
        let serial = self.next_serial;
        self.next_serial = self.next_serial.checked_add(1).context("D-Bus serial overflow")?;
        let hello = encode_method_call(serial, DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE, "Hello", None);
        self.write_all_until(&hello, deadline).context("Send D-Bus Hello")?;
        loop {
            let message = self.read_message_until(deadline)?;
            match (message.msg_type, message.reply_serial) {
                (MSG_METHOD_RETURN, Some(s)) if s == serial => return Ok(()),
                (MSG_ERROR, Some(s)) if s == serial => {
                    bail!(
                        "D-Bus Hello failed: {}",
                        message.error_name.as_deref().unwrap_or("unknown")
                    );
                }
                _ => {}
            }
        }
    }

    fn write_all_until(&mut self, mut bytes: &[u8], deadline: Instant) -> Result<()> {
        while !bytes.is_empty() {
            match self.stream.write(bytes) {
                Ok(0) => bail!("System D-Bus socket closed during write"),
                Ok(written) => bytes = &bytes[written..],
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    poll_single(self.stream.as_raw_fd(), libc::POLLOUT, deadline)?;
                }
                Err(error) => return Err(error).context("Write to system D-Bus socket"),
            }
        }
        Ok(())
    }

    fn read_sasl_line_until(&mut self, deadline: Instant) -> Result<Vec<u8>> {
        let mut chunk = [0u8; 256];
        loop {
            if let Some(pos) = self.read_buf.windows(2).position(|window| window == b"\r\n") {
                ensure!(pos <= MAX_SASL_LINE_BYTES, "D-Bus SASL line exceeded bounds");
                let line = self.read_buf[..pos].to_vec();
                self.read_buf.drain(..pos + 2);
                return Ok(line);
            }
            ensure!(self.read_buf.len() <= MAX_SASL_LINE_BYTES, "D-Bus SASL line exceeded bounds");
            match self.stream.read(&mut chunk) {
                Ok(0) => bail!("System D-Bus socket closed during SASL handshake"),
                Ok(count) => self.read_buf.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    poll_single(self.stream.as_raw_fd(), libc::POLLIN, deadline)?;
                }
                Err(error) => return Err(error).context("Read D-Bus SASL response"),
            }
        }
    }

    fn read_message_until(&mut self, deadline: Instant) -> Result<DbusMessage> {
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(message) = try_decode_message(&mut self.read_buf)? {
                return Ok(message);
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => bail!("System D-Bus socket closed before reply"),
                Ok(count) => {
                    ensure!(
                        self.read_buf.len().saturating_add(count) <= MAX_DBUS_MESSAGE_BYTES * 2,
                        "System D-Bus receive buffer exceeded bounds"
                    );
                    self.read_buf.extend_from_slice(&chunk[..count]);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    poll_single(self.stream.as_raw_fd(), libc::POLLIN, deadline)?;
                }
                Err(error) => return Err(error).context("Read D-Bus reply"),
            }
        }
    }
}

fn decode_lipc_string_reply(message: &DbusMessage, max_len: usize) -> Result<String> {
    let status = read_u32(&message.body, 0, message.little_endian)
        .context("Truncated LIPC reply status")?;
    ensure!(status == 0, "LIPC property query rejected with status {status}");
    let str_len = read_u32(&message.body, 4, message.little_endian)
        .context("Truncated LIPC reply string length")? as usize;
    ensure!(str_len <= max_len, "LIPC property value exceeded {max_len} bytes");
    let end = 8usize.checked_add(str_len).context("LIPC string length overflow")?;
    ensure!(
        end + 1 <= message.body.len() && message.body[end] == 0,
        "Malformed LIPC reply string framing"
    );
    let raw = &message.body[8..end];
    ensure!(!raw.contains(&0), "LIPC property value contains NUL byte");
    std::str::from_utf8(raw)
        .context("LIPC property value is not valid UTF-8")
        .map(str::to_owned)
}

fn is_cover_sleep_supported(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > LIPC_MAX_STRING_BYTES {
        return false;
    }
    if !bytes.iter().all(|&b| matches!(b, 9 | 10 | 13 | 32..=126)) {
        return false;
    }
    if value.trim().is_empty() || value.contains("ad_screensaver") {
        return false;
    }
    true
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
    match std::env::var("DBUS_SYSTEM_BUS_ADDRESS") {
        Ok(address) => parse_unix_bus_address(&address),
        Err(std::env::VarError::NotPresent) => Ok(PathBuf::from(DEFAULT_SYSTEM_BUS_SOCKET)),
        Err(std::env::VarError::NotUnicode(_)) => bail!("DBUS_SYSTEM_BUS_ADDRESS is not valid UTF-8"),
    }
}

fn parse_unix_bus_address(address: &str) -> Result<PathBuf> {
    let first = address.split(';').next().unwrap_or_default();
    let rest = first
        .strip_prefix("unix:")
        .context("DBUS_SYSTEM_BUS_ADDRESS must use unix:path=") ?;
    for pair in rest.split(',') {
        if let Some(raw_path) = pair.strip_prefix("path=") {
            let decoded = percent_decode(raw_path)?;
            ensure!(
                decoded.starts_with('/') && !decoded.bytes().any(|byte| byte == 0),
                "D-Bus Unix socket path must be absolute without NUL bytes"
            );
            return Ok(PathBuf::from(decoded));
        }
    }
    bail!("DBUS_SYSTEM_BUS_ADDRESS missing path= parameter")
}

fn percent_decode(raw: &str) -> Result<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            ensure!(index + 2 < bytes.len(), "Truncated percent escape in D-Bus address");
            let high = hex_nibble(bytes[index + 1])?;
            let low = hex_nibble(bytes[index + 2])?;
            out.push((high << 4) | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).context("D-Bus address path is not valid UTF-8")
}

fn hex_nibble(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => bail!("Invalid hex escape in D-Bus address"),
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn poll_single(fd: RawFd, events: libc::c_short, deadline: Instant) -> Result<()> {
    loop {
        let now = Instant::now();
        ensure!(now < deadline, "System D-Bus handshake deadline expired");
        let remaining_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .saturating_add(1)
            .min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd { fd, events, revents: 0 };
        // SAFETY: pfd is a live stack-allocated pollfd for a valid open descriptor.
        let rc = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
        if rc < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("Poll system D-Bus socket");
        }
        ensure!(rc > 0, "System D-Bus handshake timed out");
        ensure!(pfd.revents & libc::POLLNVAL == 0, "System D-Bus descriptor became invalid");
        return Ok(());
    }
}

fn align(value: usize, boundary: usize) -> usize {
    (value + (boundary - 1)) & !(boundary - 1)
}

fn pad_to(buf: &mut Vec<u8>, boundary: usize) {
    let target = align(buf.len(), boundary);
    buf.resize(target, 0);
}

fn push_dbus_string(buf: &mut Vec<u8>, text: &str) {
    pad_to(buf, 4);
    buf.extend_from_slice(&(text.len() as u32).to_le_bytes());
    buf.extend_from_slice(text.as_bytes());
    buf.push(0);
}

fn push_header_string_field(buf: &mut Vec<u8>, code: u8, type_char: u8, value: &str) {
    pad_to(buf, 8);
    buf.push(code);
    buf.push(1);
    buf.push(type_char);
    buf.push(0);
    push_dbus_string(buf, value);
}

fn push_header_signature_field(buf: &mut Vec<u8>, signature: &str) {
    pad_to(buf, 8);
    buf.push(FIELD_SIGNATURE);
    buf.push(1);
    buf.push(b'g');
    buf.push(0);
    buf.push(signature.len() as u8);
    buf.extend_from_slice(signature.as_bytes());
    buf.push(0);
}

fn encode_method_call(
    serial: u32,
    destination: &str,
    path: &str,
    interface: &str,
    member: &str,
    string_arg: Option<&str>,
) -> Vec<u8> {
    let mut body = Vec::new();
    if let Some(arg) = string_arg {
        push_dbus_string(&mut body, arg);
    }
    let mut msg = Vec::with_capacity(128 + body.len());
    msg.extend_from_slice(&[b'l', MSG_METHOD_CALL, 0, 1]);
    msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
    msg.extend_from_slice(&serial.to_le_bytes());
    msg.extend_from_slice(&0u32.to_le_bytes()); // fields length placeholder

    push_header_string_field(&mut msg, FIELD_PATH, b'o', path);
    push_header_string_field(&mut msg, FIELD_DESTINATION, b's', destination);
    push_header_string_field(&mut msg, FIELD_INTERFACE, b's', interface);
    push_header_string_field(&mut msg, FIELD_MEMBER, b's', member);
    if string_arg.is_some() {
        push_header_signature_field(&mut msg, "s");
    }
    let fields_len = (msg.len() - 16) as u32;
    msg[12..16].copy_from_slice(&fields_len.to_le_bytes());
    pad_to(&mut msg, 8);
    msg.extend_from_slice(&body);
    msg
}

fn read_u32(bytes: &[u8], offset: usize, little_endian: bool) -> Result<u32> {
    let slice: [u8; 4] = bytes
        .get(offset..offset + 4)
        .context("Truncated D-Bus u32")?
        .try_into()?;
    Ok(if little_endian {
        u32::from_le_bytes(slice)
    } else {
        u32::from_be_bytes(slice)
    })
}

fn try_decode_message(buf: &mut Vec<u8>) -> Result<Option<DbusMessage>> {
    if buf.len() < 16 {
        return Ok(None);
    }
    let little_endian = match buf[0] {
        b'l' => true,
        b'B' => false,
        other => bail!("Invalid D-Bus endianness byte: {other}"),
    };
    let msg_type = buf[1];
    ensure!((1..=4).contains(&msg_type), "Invalid D-Bus message type: {msg_type}");
    ensure!(buf[3] == 1, "Unsupported D-Bus protocol version: {}", buf[3]);

    let body_len = read_u32(buf, 4, little_endian)? as usize;
    let fields_len = read_u32(buf, 12, little_endian)? as usize;
    let fields_end = 16usize.checked_add(fields_len).context("D-Bus header overflow")?;
    let header_total = align(fields_end, 8);
    let total_len = header_total.checked_add(body_len).context("D-Bus message length overflow")?;
    ensure!(total_len <= MAX_DBUS_MESSAGE_BYTES, "D-Bus message exceeded size bound");

    if buf.len() < total_len {
        return Ok(None);
    }

    let mut interface = None;
    let mut member = None;
    let mut error_name = None;
    let mut reply_serial = None;

    let mut pos = 16usize;
    while pos < fields_end {
        pos = align(pos, 8);
        ensure!(pos + 2 <= fields_end, "Truncated D-Bus header field");
        let code = buf[pos];
        let sig_len = buf[pos + 1] as usize;
        pos += 2;
        ensure!(pos + sig_len + 1 <= fields_end, "Truncated D-Bus field signature");
        let sig = &buf[pos..pos + sig_len];
        ensure!(buf[pos + sig_len] == 0, "Unterminated D-Bus field signature");
        pos += sig_len + 1;

        match sig {
            b"s" | b"o" => {
                pos = align(pos, 4);
                let len = read_u32(buf, pos, little_endian)? as usize;
                pos += 4;
                ensure!(pos + len + 1 <= fields_end, "Truncated D-Bus header string");
                ensure!(buf[pos + len] == 0, "Unterminated D-Bus header string");
                let text = std::str::from_utf8(&buf[pos..pos + len])
                    .context("Non-UTF-8 D-Bus header string")?
                    .to_owned();
                pos += len + 1;
                match code {
                    FIELD_INTERFACE => interface = Some(text),
                    FIELD_MEMBER => member = Some(text),
                    FIELD_ERROR_NAME => error_name = Some(text),
                    _ => {}
                }
            }
            b"u" => {
                pos = align(pos, 4);
                let value = read_u32(buf, pos, little_endian)?;
                pos += 4;
                if code == FIELD_REPLY_SERIAL {
                    reply_serial = Some(value);
                }
            }
            b"g" => {
                ensure!(pos < fields_end, "Truncated D-Bus signature field");
                let len = buf[pos] as usize;
                pos += 1;
                ensure!(pos + len + 1 <= fields_end, "Truncated D-Bus signature value");
                ensure!(buf[pos + len] == 0, "Unterminated D-Bus signature value");
                pos += len + 1;
            }
            b"y" => {
                ensure!(pos + 1 <= fields_end, "Truncated D-Bus byte field");
                pos += 1;
            }
            b"b" | b"i" | b"h" => {
                pos = align(pos, 4);
                ensure!(pos + 4 <= fields_end, "Truncated D-Bus 32-bit field");
                pos += 4;
            }
            b"n" | b"q" => {
                pos = align(pos, 2);
                ensure!(pos + 2 <= fields_end, "Truncated D-Bus 16-bit field");
                pos += 2;
            }
            b"x" | b"t" | b"d" => {
                pos = align(pos, 8);
                ensure!(pos + 8 <= fields_end, "Truncated D-Bus 64-bit field");
                pos += 8;
            }
            _ => bail!("Unsupported D-Bus header field signature"),
        }
    }

    let body = if msg_type == MSG_METHOD_RETURN && body_len > 0 {
        buf[header_total..total_len].to_vec()
    } else {
        Vec::new()
    };
    buf.drain(..total_len);
    Ok(Some(DbusMessage {
        little_endian,
        msg_type,
        interface,
        member,
        error_name,
        reply_serial,
        body,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;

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

    fn read_msg(stream: &mut UnixStream) -> (u32, DbusMessage, Vec<u8>) {
        let mut hdr = [0u8; 16];
        stream.read_exact(&mut hdr).unwrap();
        let body_len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
        let serial = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let fields_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
        let total = align(16 + fields_len, 8) + body_len;
        let mut full = Vec::with_capacity(total);
        full.extend_from_slice(&hdr);
        full.resize(total, 0);
        stream.read_exact(&mut full[16..]).unwrap();
        let body = full[align(16 + fields_len, 8)..].to_vec();
        let mut copy = full.clone();
        let decoded = try_decode_message(&mut copy).unwrap().unwrap();
        (serial, decoded, body)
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
            poll_single(obs.as_raw_fd(), libc::POLLIN, deadline).unwrap();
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
