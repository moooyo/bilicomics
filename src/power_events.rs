//! Unified Kindle supervisor lifecycle protocol re-exports (backed by
//! `kindle_hw::supervisor_protocol`) and helper power-event relay utilities.

use anyhow::{Context, Result, ensure};

#[cfg(any(not(unix), test))]
use std::io::{Read, Write};

pub use kindle_hw::supervisor_protocol::{
    LaunchMode, LifecycleTick, ManagedDisplayBridge, ManagedLifecycleConfig,
    ManagedLifecycleController, ManagedSleepHooks, NativeSnapshotRecord, PendingSignals,
    SignalBridge, SleepAckRecord, SleepRequestRecord, SnapshotEpdc, SnapshotPortrait,
    SupervisorContext, WakeAckRecord, WakeRequestRecord, WakeSnapshotRecord,
};

#[cfg(unix)]
pub(crate) mod dbus_observer;
#[cfg(unix)]
mod native_relay;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PowerEvent {
    Suspend,
    Resume,
    Quit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PowerAck {
    pub checkpoint_saved: bool,
    pub sleep_cover_presented: bool,
}

impl PowerAck {
    pub fn saved() -> Self {
        Self {
            checkpoint_saved: true,
            sleep_cover_presented: false,
        }
    }

    pub fn checkpoint_error() -> Self {
        Self {
            checkpoint_saved: false,
            sleep_cover_presented: false,
        }
    }

    pub fn with_sleep_cover(mut self, presented: bool) -> Self {
        self.sleep_cover_presented = presented && self.checkpoint_saved;
        self
    }
}

const MAX_NATIVE_POWER_RECORD_BYTES: usize = 256;

/// Subscribe to native power events over the system D-Bus and serialize them
/// with supervisor barriers through one FIFO writer.
pub fn relay_native_power_events() -> Result<()> {
    #[cfg(unix)]
    {
        use std::{fs::File, os::fd::FromRawFd};
        fn duplicate(descriptor: libc::c_int) -> Result<File> {
            // SAFETY: fcntl duplicates an existing standard stream without
            // transferring ownership of the original descriptor.
            let duplicated = unsafe { libc::fcntl(descriptor, libc::F_DUPFD_CLOEXEC, 4) };
            ensure!(duplicated >= 0, "Duplicate native power relay stream");
            // SAFETY: the successful duplication has exactly one File owner.
            Ok(unsafe { File::from_raw_fd(duplicated) })
        }
        native_relay::run(duplicate(3)?, duplicate(libc::STDOUT_FILENO)?)
    }
    #[cfg(not(unix))]
    {
        relay_native_power_records(std::io::stdin().lock(), std::io::stdout().lock())
    }
}

#[cfg(any(not(unix), test))]
fn relay_native_power_records(mut input: impl Read, mut output: impl Write) -> Result<()> {
    let mut pending = [0u8; MAX_NATIVE_POWER_RECORD_BYTES];
    let mut count = 0;
    let mut buffer = [0u8; MAX_NATIVE_POWER_RECORD_BYTES];
    loop {
        let received = match input.read(&mut buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result.context("Read native power event stream")?,
        };
        if received == 0 {
            ensure!(
                count == 0,
                "The native power event stream ended with an incomplete record"
            );
            return Ok(());
        }
        for &byte in &buffer[..received] {
            ensure!(
                count < MAX_NATIVE_POWER_RECORD_BYTES - 1 || byte == b'\n',
                "The native power event record is too large"
            );
            ensure!(
                byte == b'\n' || (b' '..=b'~').contains(&byte),
                "The native power event record contains unsupported bytes"
            );
            pending[count] = byte;
            count += 1;
            if byte != b'\n' {
                continue;
            }
            validate_native_power_record(&pending[..count])?;
            let written = loop {
                match output.write(&pending[..count]) {
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    result => break result.context("Forward native power event record")?,
                }
            };
            ensure!(
                written == count,
                "The native power event record was not written atomically"
            );
            output.flush().context("Flush native power event record")?;
            count = 0;
        }
    }
}

fn validate_native_power_record(record: &[u8]) -> Result<()> {
    use kindle_hw::powerd::PowerdEvent;
    let line = std::str::from_utf8(
        record
            .strip_suffix(b"\n")
            .context("Incomplete native power event record")?,
    )?;
    let event = line.split(' ').next().unwrap_or_default();
    let known = matches!(
        PowerdEvent::from_signal_name(event),
        Some(
            PowerdEvent::GoingToScreenSaver
                | PowerdEvent::OutOfScreenSaver
                | PowerdEvent::ExitingScreenSaver
                | PowerdEvent::WakeupFromSuspend
                | PowerdEvent::UsbConfigured
        )
    );
    ensure!(
        known,
        "The native power event stream contains an unknown event"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    use kindle_hw::supervisor_protocol::{
        REC_NONCE, REC_PID, REC_SLEEP_ACK, REC_SLEEP_REQUEST, REC_WAKE_ACK, REC_WAKE_REQUEST,
        REC_WAKE_SNAPSHOT,
    };

    const NONCE: &str = "0123456789abcdef0123456789abcdef";

    #[derive(Default)]
    struct PowerPackets(Vec<Vec<u8>>);

    impl Write for PowerPackets {
        fn write(&mut self, value: &[u8]) -> std::io::Result<usize> {
            self.0.push(value.to_owned());
            Ok(value.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct PowerChunks {
        bytes: std::io::Cursor<Vec<u8>>,
        size: usize,
    }

    impl Read for PowerChunks {
        fn read(&mut self, target: &mut [u8]) -> std::io::Result<usize> {
            let length = target.len().min(self.size);
            self.bytes.read(&mut target[..length])
        }
    }

    #[test]
    fn native_power_relay_frames_split_and_bulk_input_as_atomic_short_records() {
        let records = [
            "goingToScreenSaver 2\n",
            "outOfScreenSaver 1\n",
            "exitingScreenSaver 1\n",
            "wakeupFromSuspend 0\n",
            "usbConfigured 1\n",
        ];
        let bytes = records.concat().into_bytes();
        for size in [1, 2, 17, 256, 4096] {
            let mut output = PowerPackets::default();
            relay_native_power_records(
                PowerChunks {
                    bytes: std::io::Cursor::new(bytes.clone()),
                    size,
                },
                &mut output,
            )
            .unwrap();
            assert_eq!(
                output.0,
                records
                    .iter()
                    .map(|value| value.as_bytes().to_owned())
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn native_power_relay_rejects_unknown_binary_and_incomplete_records() {
        for record in [
            b"unknown 1\n".as_slice(),
            b"\n",
            b"goingToScreenSaver 1\r\n",
            b"goingToScreenSaver\x00 1\n",
            b"outOfScreenSaver 1",
        ] {
            let mut output = PowerPackets::default();
            assert!(relay_native_power_records(record, &mut output).is_err());
            assert!(output.0.is_empty());
        }
        let mut output = PowerPackets::default();
        assert!(
            relay_native_power_records(b"wakeupFromSuspend 0\npartial".as_slice(), &mut output)
                .is_err()
        );
        assert_eq!(output.0, vec![b"wakeupFromSuspend 0\n".to_vec()]);
    }

    #[test]
    fn native_power_relay_bounds_unterminated_input_before_allocating_another_record() {
        let prefix = b"goingToScreenSaver ";
        let mut maximum = prefix.to_vec();
        maximum.resize(MAX_NATIVE_POWER_RECORD_BYTES - 1, b'1');
        maximum.push(b'\n');
        let mut output = PowerPackets::default();
        relay_native_power_records(maximum.as_slice(), &mut output).unwrap();
        assert_eq!(output.0, vec![maximum.clone()]);
        for record in [vec![b'x'; MAX_NATIVE_POWER_RECORD_BYTES], {
            let mut value = maximum;
            value.insert(value.len() - 1, b'1');
            value
        }] {
            let mut output = PowerPackets::default();
            assert!(relay_native_power_records(record.as_slice(), &mut output).is_err());
            assert!(output.0.is_empty());
        }
    }

    #[test]
    fn native_power_relay_never_retries_a_partial_output_write() {
        struct Short {
            writes: usize,
        }
        impl Write for Short {
            fn write(&mut self, value: &[u8]) -> std::io::Result<usize> {
                self.writes += 1;
                Ok(value.len() - 1)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut output = Short { writes: 0 };
        assert!(relay_native_power_records(b"wakeupFromSuspend 0\n".as_slice(), &mut output).is_err());
        assert_eq!(output.writes, 1);
    }

    #[test]
    fn native_power_relay_retries_only_interrupted_reads_and_writes() {
        struct InterruptedRead {
            first: bool,
            bytes: std::io::Cursor<Vec<u8>>,
        }
        impl Read for InterruptedRead {
            fn read(&mut self, value: &mut [u8]) -> std::io::Result<usize> {
                if self.first {
                    self.first = false;
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                self.bytes.read(value)
            }
        }
        struct InterruptedWrite {
            first: bool,
            packets: PowerPackets,
        }
        impl Write for InterruptedWrite {
            fn write(&mut self, value: &[u8]) -> std::io::Result<usize> {
                if self.first {
                    self.first = false;
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                self.packets.write(value)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let bytes = b"goingToScreenSaver 2\n".to_vec();
        let mut output = InterruptedWrite {
            first: true,
            packets: PowerPackets::default(),
        };
        relay_native_power_records(
            InterruptedRead {
                first: true,
                bytes: std::io::Cursor::new(bytes.clone()),
            },
            &mut output,
        )
        .unwrap();
        assert_eq!(output.packets.0, vec![bytes]);
    }

    #[test]
    fn unified_supervisor_protocol_cover_sleep_and_wake_roundtrip() {
        #[derive(Default)]
        struct MockDisplay {
            cover_done: bool,
            parked: bool,
            resumed: bool,
        }
        impl ManagedDisplayBridge for MockDisplay {
            fn request_sleep_presentation(&mut self) -> std::io::Result<u64> {
                Ok(42)
            }
            fn sleep_presentation_completed(&mut self, token: u64) -> std::io::Result<bool> {
                assert_eq!(token, 42);
                Ok(self.cover_done)
            }
            fn begin_pause(&mut self) -> std::io::Result<()> {
                self.parked = true;
                Ok(())
            }
            fn is_parked(&self) -> bool {
                self.parked
            }
            fn apply_wake_snapshot(&mut self, _snapshot: &WakeSnapshotRecord) -> std::io::Result<()> {
                Ok(())
            }
            fn resume(&mut self) -> std::io::Result<()> {
                self.parked = false;
                self.resumed = true;
                Ok(())
            }
        }
        #[derive(Default)]
        struct MockHooks {
            cover_visible: bool,
            prepared: usize,
            resumed: usize,
        }
        impl ManagedSleepHooks for MockHooks {
            fn present_cover(&mut self) -> bool {
                self.cover_visible = true;
                true
            }
            fn hide_cover(&mut self) {
                self.cover_visible = false;
            }
            fn prepare_sleep(&mut self) -> std::io::Result<()> {
                self.prepared += 1;
                Ok(())
            }
            fn resume_after_sleep(&mut self) -> std::io::Result<()> {
                self.resumed += 1;
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        for (name, val) in [
            (REC_PID, format!("{}\n", std::process::id())),
            (REC_NONCE, format!("{NONCE}\n")),
        ] {
            let p = dir.path().join(name);
            fs::write(&p, val).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let ctx = SupervisorContext::open(dir.path(), 1, NONCE, LaunchMode::Normal, false, false)
            .unwrap();
        ctx.publish_lifecycle_ready(true).unwrap();

        let cfg = ManagedLifecycleConfig {
            park_with_sigstop: false,
            abort_outbound_tcp_on_sleep: false,
            ..ManagedLifecycleConfig::default()
        };
        let mut ctrl = ManagedLifecycleController::new(ctx, cfg);
        let mut display = MockDisplay::default();
        let mut hooks = MockHooks::default();

        let sleep_req = SleepRequestRecord {
            generation: 1,
            nonce: NONCE.to_owned(),
            cycle: 1,
            allow_cover: true,
        };
        let p = dir.path().join(REC_SLEEP_REQUEST);
        fs::write(&p, sleep_req.format_line()).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();

        let t0 = Instant::now();
        assert_eq!(
            ctrl.tick(
                PendingSignals {
                    suspend: true,
                    ..PendingSignals::default()
                },
                t0,
                &mut display,
                &mut hooks,
            )
            .unwrap(),
            LifecycleTick::ActiveTransition
        );
        assert!(hooks.cover_visible);

        display.cover_done = true;
        assert_eq!(
            ctrl.tick(
                PendingSignals::default(),
                t0 + Duration::from_millis(50),
                &mut display,
                &mut hooks,
            )
            .unwrap(),
            LifecycleTick::ActiveTransition
        );
        assert_eq!(hooks.prepared, 1);

        assert_eq!(
            ctrl.tick(
                PendingSignals::default(),
                t0 + Duration::from_millis(80),
                &mut display,
                &mut hooks,
            )
            .unwrap(),
            LifecycleTick::Suspended {
                cover_presented: true
            }
        );
        let ack = SleepAckRecord::parse(&fs::read_to_string(dir.path().join(REC_SLEEP_ACK)).unwrap())
            .unwrap();
        assert!(ack.cover_presented && ack.ok && ack.cycle == 1);

        let wake_snap = WakeSnapshotRecord {
            generation: 1,
            nonce: NONCE.to_owned(),
            cycle: 1,
            epdc: SnapshotEpdc::Framebuffer,
            portrait: SnapshotPortrait::Calibrated,
            fb_rotate: 0,
        };
        let ws = dir.path().join(REC_WAKE_SNAPSHOT);
        fs::write(&ws, wake_snap.format_line()).unwrap();
        fs::set_permissions(&ws, fs::Permissions::from_mode(0o600)).unwrap();

        let wake_req = WakeRequestRecord {
            generation: 1,
            nonce: NONCE.to_owned(),
            cycle: 1,
        };
        let wr = dir.path().join(REC_WAKE_REQUEST);
        fs::write(&wr, wake_req.format_line()).unwrap();
        fs::set_permissions(&wr, fs::Permissions::from_mode(0o600)).unwrap();

        assert_eq!(
            ctrl.tick(
                PendingSignals {
                    resume: true,
                    ..PendingSignals::default()
                },
                t0 + Duration::from_secs(1),
                &mut display,
                &mut hooks,
            )
            .unwrap(),
            LifecycleTick::Resumed
        );
        assert!(!hooks.cover_visible);
        assert!(display.resumed);
        assert_eq!(hooks.resumed, 1);

        let wack = WakeAckRecord::parse(&fs::read_to_string(dir.path().join(REC_WAKE_ACK)).unwrap())
            .unwrap();
        assert!(wack.ok && wack.cycle == 1);
    }
}
