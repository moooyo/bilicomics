//! Unified Kindle supervisor lifecycle protocol re-exports (backed by
//! `kindle_hw::supervisor_protocol`) and helper power-event relay utilities.

use anyhow::{Context, Result, ensure};

#[cfg(any(not(unix), test))]
use std::io::{Read, Write};

pub use kindle_hw::supervisor_protocol::{
    LaunchMode, NativeSnapshot, SnapshotEpdc, SnapshotPortrait, SupervisorLifecycleClient,
    SupervisorLockIdentity,
};
pub use kindle_hw::supervisor_sock::{
    InitialHandshake, ManagedSocketLifecycle, SocketLifecycleEvent, SupervisorSockEndpoint,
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
    use std::time::Duration;

    use kindle_hw::supervisor_sock::{IpcMessage, IpcMsgType, RecvOutcome};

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
        let (sup, app) = SupervisorSockEndpoint::pair().unwrap();
        let mut client = SupervisorLifecycleClient::from_endpoint(app);

        sup.send(&IpcMessage::hello_snapshot(
            1,
            SnapshotEpdc::Y8,
            SnapshotPortrait::Fixed,
            0,
            LaunchMode::Normal,
            false,
        ))
        .unwrap();

        let hello = client
            .wait_initial_handshake(Duration::from_secs(1))
            .unwrap();
        assert_eq!(hello.generation, 1);
        assert_eq!(hello.epdc, SnapshotEpdc::Y8);
        assert_eq!(hello.portrait, SnapshotPortrait::Fixed);
        assert_eq!(hello.launch_mode, LaunchMode::Normal);

        client.send_lifecycle_ready(true).unwrap();
        let RecvOutcome::Message(ready) = sup.recv_timeout(Some(Duration::from_secs(1))).unwrap()
        else {
            panic!("expected LIFECYCLE_READY");
        };
        assert_eq!(ready.msg_type, IpcMsgType::LifecycleReady);
        assert!(ready.framebuffer8_cap());

        sup.send(&IpcMessage::sleep_req(1, 1, true)).unwrap();
        match client.poll_event(Some(Duration::from_secs(1))).unwrap() {
            SocketLifecycleEvent::SleepRequest {
                cycle: 1,
                allow_cover: true,
            } => {}
            other => panic!("expected SleepRequest(1, true), got {other:?}"),
        }

        client.ack_sleep(1, true, true).unwrap();
        let RecvOutcome::Message(sleep_ack) =
            sup.recv_timeout(Some(Duration::from_secs(1))).unwrap()
        else {
            panic!("expected SLEEP_ACK");
        };
        assert_eq!(sleep_ack.msg_type, IpcMsgType::SleepAck);
        assert_eq!(sleep_ack.cycle, 1);
        assert!(sleep_ack.cover_presented() && sleep_ack.is_ok());

        sup.send(&IpcMessage::wake_req(
            1,
            1,
            Some((SnapshotEpdc::Framebuffer, SnapshotPortrait::Calibrated, 0)),
        ))
        .unwrap();
        match client.poll_event(Some(Duration::from_secs(1))).unwrap() {
            SocketLifecycleEvent::WakeRequest {
                cycle: 1,
                epdc: SnapshotEpdc::Framebuffer,
                portrait: SnapshotPortrait::Calibrated,
                fb_rotate: 0,
                ..
            } => {}
            other => panic!("expected WakeRequest(1, Framebuffer, Calibrated, 0), got {other:?}"),
        }

        client.ack_wake(1, true).unwrap();
        let RecvOutcome::Message(wake_ack) =
            sup.recv_timeout(Some(Duration::from_secs(1))).unwrap()
        else {
            panic!("expected WAKE_ACK");
        };
        assert_eq!(wake_ack.msg_type, IpcMsgType::WakeAck);
        assert_eq!(wake_ack.cycle, 1);
        assert!(wake_ack.is_ok());

        client.send_ordinary_exit().unwrap();
        let RecvOutcome::Message(exit_msg) =
            sup.recv_timeout(Some(Duration::from_secs(1))).unwrap()
        else {
            panic!("expected ORDINARY_EXIT");
        };
        assert_eq!(exit_msg.msg_type, IpcMsgType::OrdinaryExit);
        assert_eq!(exit_msg.exit_pid(), Some(std::process::id()));
    }
}
