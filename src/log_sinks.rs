//! Bounded production log sink multiplexer and startup priority helpers for
//! `kindle-launcher-helper`.
//!
//! Replaces the two nested shell/subshell log sink trees in `launch.sh` with a
//! single session-leader process that validates, rotates, and drains both
//! `launcher` and `application` FIFOs via `poll(2)` using pure syscalls.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};

pub const LOG_BYTE_LIMIT: u64 = 1024 * 1024;
const STREAM_NAMES: [&str; 2] = ["launcher", "application"];
const STARTUP_BOOST_NICE: libc::c_int = -5;

/// Best-effort boost for the launcher parent process and current process during
/// the brief startup critical path (ignored cleanly when unprivileged).
#[cfg(target_os = "linux")]
pub fn boost_startup_priority() {
    // SAFETY: `getppid` and `setpriority` are async-safe kernel syscalls;
    // permission errors on unprivileged hosts are intentionally ignored.
    unsafe {
        let ppid = libc::getppid();
        if ppid > 1 {
            let _ = libc::setpriority(libc::PRIO_PROCESS, ppid as libc::id_t, STARTUP_BOOST_NICE);
        }
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, STARTUP_BOOST_NICE);
    }
}

#[cfg(not(target_os = "linux"))]
pub fn boost_startup_priority() {}

/// Restore normal scheduling priority (nice 0) for the current process once
/// startup critical work finishes.
#[cfg(target_os = "linux")]
pub fn restore_normal_priority() {
    // SAFETY: `setpriority` for self (who=0) to nice 0 is always safe.
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 0);
    }
}

#[cfg(not(target_os = "linux"))]
pub fn restore_normal_priority() {}

#[cfg(unix)]
fn write_atomic(target: &Path, content: &[u8]) -> Result<()> {
    let mut pending = target.as_os_str().to_os_string();
    pending.push(".pending");
    let pending = PathBuf::from(pending);
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&pending)
            .with_context(|| format!("Create pending file {}", pending.display()))?;
        file.write_all(content)?;
    }
    fs::rename(&pending, target)
        .with_context(|| format!("Atomically publish {}", target.display()))?;
    Ok(())
}

#[cfg(unix)]
fn replace_log_file_atomically(lock_dir: &Path, logs_dir: &Path, name: &str, suffix: &str, dest: &Path, content: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    // Try staging in lock_dir first (preserving existing lock-dir pending names),
    // and fall back to a private staging file inside logs_dir on EXDEV (e.g.
    // `/tmp` tmpfs -> `/mnt/us` FAT32).
    let lock_pending = lock_dir.join(format!("log-{name}-{suffix}.pending"));
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&lock_pending)?;
        file.write_all(content)?;
    }
    match fs::rename(&lock_pending, dest) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            let _ = fs::remove_file(&lock_pending);
            let local_pending = logs_dir.join(format!(".{name}-{suffix}.pending"));
            let write_res = (|| -> io::Result<()> {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(&local_pending)?;
                file.write_all(content)?;
                drop(file);
                fs::rename(&local_pending, dest)
            })();
            if write_res.is_err() {
                let _ = fs::remove_file(&local_pending);
            }
            write_res.with_context(|| format!("Replace log file {}", dest.display()))
        }
        Err(err) => {
            let _ = fs::remove_file(&lock_pending);
            Err(err).with_context(|| format!("Rename staged log to {}", dest.display()))
        }
    }
}

#[cfg(unix)]
fn open_verified_regular(path: &Path, writable_append: bool) -> Result<(File, u64)> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let mut opts = OpenOptions::new();
    if writable_append {
        opts.read(true).write(true).append(true);
    } else {
        opts.read(true);
    }
    // O_NONBLOCK ensures a hostile FIFO cannot hang open(2); O_NOFOLLOW rejects symlinks.
    let file = opts
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("Open verified log leaf {}", path.display()))?;
    let meta = file.metadata().context("Stat opened log leaf")?;
    ensure!(meta.is_file(), "Log leaf is not a regular file: {}", path.display());
    ensure!(meta.nlink() == 1, "Log leaf must not be a hardlink: {}", path.display());
    Ok((file, meta.len()))
}

#[cfg(unix)]
fn read_tail_bytes(file: &mut File, len: u64, limit: u64) -> Result<Vec<u8>> {
    let take = len.min(limit) as usize;
    let start = len.saturating_sub(limit);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; take];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

#[cfg(unix)]
fn prepare_and_open_log(lock_dir: &Path, logs_dir: &Path, name: &str) -> Result<(File, u64)> {
    use std::os::unix::fs::OpenOptionsExt;

    let log_path = logs_dir.join(format!("{name}.log"));
    let backup_path = logs_dir.join(format!("{name}.log.1"));

    // Reject symlinks explicitly before any open/create.
    for candidate in [&log_path, &backup_path] {
        if let Ok(meta) = fs::symlink_metadata(candidate) {
            ensure!(!meta.file_type().is_symlink(), "Refusing symlink log leaf {}", candidate.display());
        }
    }

    // Validate and trim backup if present.
    match fs::symlink_metadata(&backup_path) {
        Ok(_) => {
            let (mut backup, backup_len) = open_verified_regular(&backup_path, false)?;
            if backup_len > LOG_BYTE_LIMIT {
                let tail = read_tail_bytes(&mut backup, backup_len, LOG_BYTE_LIMIT)?;
                // Re-verify backup leaf wasn't swapped before replacing.
                let (_, recheck_len) = open_verified_regular(&backup_path, false)?;
                ensure!(recheck_len == backup_len, "Backup log changed during trim");
                replace_log_file_atomically(lock_dir, logs_dir, name, "archive", &backup_path, &tail)?;
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("Inspect backup log {}", backup_path.display())),
    }

    // Create log file exclusively if missing.
    if matches!(fs::symlink_metadata(&log_path), Err(ref err) if err.kind() == ErrorKind::NotFound) {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&log_path)
            .with_context(|| format!("Create log file {}", log_path.display()))?;
    }

    let (mut file, len) = open_verified_regular(&log_path, true)?;
    if len >= LOG_BYTE_LIMIT {
        let tail = read_tail_bytes(&mut file, len, LOG_BYTE_LIMIT)?;
        // Re-verify target wasn't swapped before rotating.
        let (_, recheck_len) = open_verified_regular(&log_path, false)?;
        ensure!(recheck_len == len, "Active log changed during rotation");
        // Verify backup is still safe if it exists.
        if fs::symlink_metadata(&backup_path).is_ok() {
            let _ = open_verified_regular(&backup_path, false)?;
        }
        replace_log_file_atomically(lock_dir, logs_dir, name, "archive", &backup_path, &tail)?;
        replace_log_file_atomically(lock_dir, logs_dir, name, "empty", &log_path, b"")?;
        let (fresh, fresh_len) = open_verified_regular(&log_path, true)?;
        ensure!(fresh_len <= LOG_BYTE_LIMIT, "Fresh log exceeded byte quota");
        Ok((fresh, LOG_BYTE_LIMIT - fresh_len))
    } else {
        Ok((file, LOG_BYTE_LIMIT - len))
    }
}

#[cfg(unix)]
fn open_fifo_nonblocking(path: &Path) -> Result<File> {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("Open log FIFO {}", path.display()))?;
    let meta = file.metadata()?;
    ensure!(meta.file_type().is_fifo(), "Log input is not a FIFO: {}", path.display());
    Ok(file)
}

#[cfg(unix)]
fn self_process_birth() -> Option<String> {
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    let tail = stat.rsplit_once(") ")?.1;
    tail.split_whitespace().nth(19).map(str::to_owned)
}

#[cfg(unix)]
fn notify_unexpected_exit(lock_dir: &Path, header: &str, stream_name: &str, status: i32) {
    let stopping = fs::read_to_string(lock_dir.join("log-stopping")).unwrap_or_default();
    if stopping.trim() == header {
        return;
    }
    let pid = std::process::id();
    let Some(birth) = self_process_birth() else { return; };
    let record = format!("{header}:{pid}:{birth}:{status}\n");
    let _ = write_atomic(&lock_dir.join(format!("log-{stream_name}-exit")), record.as_bytes());
    use std::os::unix::fs::OpenOptionsExt;
    if let Ok(mut events) = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(lock_dir.join("power-events"))
    {
        let notice = format!("_bilicomics_log_sink_exit {header} {stream_name} {pid} {birth}\n");
        let _ = events.write_all(notice.as_bytes());
    }
}

#[cfg(unix)]
struct StreamSink {
    name: &'static str,
    fifo: Option<File>,
    log_file: Option<File>,
    remaining: u64,
}

/// Serve both `launcher` and `application` production log FIFOs in a single
/// session-leader process with 1 MiB rotation/quota enforcement and non-blocking
/// overflow draining.
#[cfg(unix)]
pub fn serve_logs(lock_dir: &Path, logs_dir: &Path, header: &str) -> Result<()> {
    // Ignore termination signals so launcher cleanup drains FIFOs to EOF cleanly.
    // SAFETY: installing SIG_IGN for standard signals is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        let _ = libc::setsid();
    }
    boost_startup_priority();
    let result = serve_logs_inner(lock_dir, logs_dir, header, true);
    restore_normal_priority();
    result
}

#[cfg(unix)]
fn serve_logs_inner(lock_dir: &Path, logs_dir: &Path, header: &str, drop_priority_after_ready: bool) -> Result<()> {
    use std::os::fd::AsRawFd;

    let logs_meta = fs::symlink_metadata(logs_dir)
        .with_context(|| format!("Inspect logs directory {}", logs_dir.display()))?;
    ensure!(
        !logs_meta.file_type().is_symlink() && logs_meta.is_dir(),
        "Logs directory must be a real directory: {}",
        logs_dir.display()
    );

    let pid = std::process::id();
    let mut streams: Vec<StreamSink> = Vec::with_capacity(2);
    for name in STREAM_NAMES {
        let (log_file, remaining) = prepare_and_open_log(lock_dir, logs_dir, name)?;
        let fifo = open_fifo_nonblocking(&lock_dir.join(format!("log-{name}-pipe")))?;
        streams.push(StreamSink {
            name,
            fifo: Some(fifo),
            log_file: Some(log_file),
            remaining,
        });
    }

    // Publish both readiness markers atomically only after both logs & FIFOs passed validation.
    for stream in &streams {
        let ready_content = format!("{header}:{pid}:ok\n");
        write_atomic(
            &lock_dir.join(format!("log-{}-ready", stream.name)),
            ready_content.as_bytes(),
        )?;
    }

    // Startup critical path for logging is complete; drop background drain back to nice 0.
    if drop_priority_after_ready {
        restore_normal_priority();
    }

    let mut buf = [0u8; 65536];
    loop {
        let mut polls = [
            libc::pollfd {
                fd: streams[0].fifo.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: streams[1].fifo.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if polls[0].fd < 0 && polls[1].fd < 0 {
            break;
        }
        // SAFETY: `polls` is a valid 2-element pollfd array.
        let rc = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            notify_unexpected_exit(lock_dir, header, "application", 1);
            return Err(err).context("Poll production log FIFOs");
        }

        for idx in 0..2 {
            let revents = polls[idx].revents;
            if revents == 0 {
                continue;
            }
            let stream = &mut streams[idx];
            loop {
                let read_result = match stream.fifo.as_mut() {
                    Some(fifo) => fifo.read(&mut buf),
                    None => break,
                };
                match read_result {
                    Ok(0) => {
                        stream.fifo = None;
                        break;
                    }
                    Ok(n) => {
                        if let Some(log_file) = stream.log_file.as_mut()
                            && stream.remaining > 0
                        {
                            let to_write = (n as u64).min(stream.remaining) as usize;
                            if log_file.write_all(&buf[..to_write]).is_ok() {
                                stream.remaining -= to_write as u64;
                                if stream.remaining == 0 {
                                    if log_file.metadata().is_ok_and(|m| m.len() == LOG_BYTE_LIMIT) {
                                        let _ = fs::write(
                                            lock_dir.join(format!("log-{}-quota", stream.name)),
                                            format!("{header}\n"),
                                        );
                                    }
                                    stream.log_file = None;
                                }
                            } else {
                                stream.log_file = None;
                            }
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => {
                        let name = stream.name;
                        notify_unexpected_exit(lock_dir, header, name, 1);
                        bail!("Read failure on production log FIFO {name}");
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn serve_logs(_lock_dir: &Path, _logs_dir: &Path, _header: &str) -> Result<()> {
    bail!("Production log sink multiplexer is supported on Unix platforms only")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn mkfifo(path: &Path) -> Result<()> {
        let c = std::ffi::CString::new(path.to_string_lossy().as_bytes())?;
        // SAFETY: valid NUL-terminated path for mkfifo.
        let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
        ensure!(rc == 0, "mkfifo failed: {}", io::Error::last_os_error());
        Ok(())
    }

    #[test]
    fn rotation_preserves_tail_and_rejects_hostile_leaves() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let lock = dir.path().join("lock");
        let logs = dir.path().join("logs");
        fs::create_dir_all(&lock)?;
        fs::create_dir_all(&logs)?;

        // Oversized active log rotates into .1 with exact 1 MiB tail.
        let oversized = vec![b'A'; (LOG_BYTE_LIMIT as usize) + 17];
        fs::write(logs.join("launcher.log"), &oversized)?;
        let (_file, remaining) = prepare_and_open_log(&lock, &logs, "launcher")?;
        assert_eq!(remaining, LOG_BYTE_LIMIT);
        assert_eq!(fs::metadata(logs.join("launcher.log"))?.len(), 0);
        assert_eq!(fs::metadata(logs.join("launcher.log.1"))?.len(), LOG_BYTE_LIMIT);

        // Hostile symlink, directory, FIFO, and hardlink must all fail without modifying target.
        let target = dir.path().join("unrelated");
        fs::write(&target, b"keep-me")?;
        for kind in ["symlink", "dir", "fifo", "hardlink"] {
            let hostile = logs.join("application.log");
            let _ = fs::remove_file(&hostile);
            let _ = fs::remove_dir(&hostile);
            match kind {
                "symlink" => symlink(&target, &hostile)?,
                "dir" => fs::create_dir(&hostile)?,
                "fifo" => mkfifo(&hostile)?,
                "hardlink" => fs::hard_link(&target, &hostile)?,
                _ => unreachable!(),
            }
            assert!(
                prepare_and_open_log(&lock, &logs, "application").is_err(),
                "Expected hostile {kind} log leaf to be rejected"
            );
            assert_eq!(fs::read(&target)?, b"keep-me");
        }
        Ok(())
    }

    #[test]
    fn serve_logs_enforces_quota_and_drains_burst_to_eof() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let lock = dir.path().join("lock");
        let logs = dir.path().join("logs");
        fs::create_dir_all(&lock)?;
        fs::create_dir_all(&logs)?;
        mkfifo(&lock.join("log-launcher-pipe"))?;
        mkfifo(&lock.join("log-application-pipe"))?;

        // Open both FIFOs O_RDWR like launch.sh so writers don't block before server opens.
        let mut w_launcher = OpenOptions::new().read(true).write(true).open(lock.join("log-launcher-pipe"))?;
        let mut w_app = OpenOptions::new().read(true).write(true).open(lock.join("log-application-pipe"))?;

        let lock_bg = lock.clone();
        let logs_bg = logs.clone();
        let handle = std::thread::spawn(move || {
            serve_logs_inner(&lock_bg, &logs_bg, "1:0123456789abcdef0123456789abcdef", false)
        });

        // Wait for both ready files.
        for _ in 0..200 {
            if lock.join("log-launcher-ready").is_file() && lock.join("log-application-ready").is_file() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(lock.join("log-launcher-ready").is_file());
        assert!(lock.join("log-application-ready").is_file());

        // Write a small burst to launcher and a 2 MiB burst to application.
        w_launcher.write_all(b"hello-launcher\n")?;
        let chunk = vec![b'B'; 65536];
        for _ in 0..32 {
            w_app.write_all(&chunk)?;
        }
        drop(w_launcher);
        drop(w_app);

        handle.join().expect("serve_logs thread")?;
        assert_eq!(fs::read(logs.join("launcher.log"))?, b"hello-launcher\n");
        assert_eq!(fs::metadata(logs.join("application.log"))?.len(), LOG_BYTE_LIMIT);
        assert!(lock.join("log-application-quota").is_file());
        Ok(())
    }
}
