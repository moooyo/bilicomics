//! Bounded native helper commands delegated to `kindle_hw::system::CommandPool`.

use std::io;
use std::path::Path;
use std::time::Duration;

use kindle_hw::system::{BoundedCommandOptions, CommandPool};

const MAX_IN_FLIGHT: u32 = 8;
const MAX_OUTPUT_BYTES: usize = 4096;

static COMMAND_POOL: CommandPool = CommandPool::new(MAX_IN_FLIGHT);

/// Run a native helper with one deadline for spawn, output and child exit.
///
/// Output must be UTF-8 and may contain at most `output_limit` bytes, with a
/// maximum configurable limit of 4096 bytes. No reader thread is created.
/// At most eight commands, including killed children awaiting reaping, may
/// be in flight. Exhausted capacity rejects a command before it is spawned.
/// Cleanup signals the private command process group and its leader.
pub fn run_bounded_command(
    program: &Path,
    arguments: &[&str],
    timeout: Duration,
    output_limit: usize,
) -> io::Result<String> {
    if output_limit > MAX_OUTPUT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Native command output limit exceeds 4096 bytes",
        ));
    }
    let Some(program_str) = program.to_str() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Native command path is not valid UTF-8",
        ));
    };
    let options = BoundedCommandOptions {
        max_output_bytes: output_limit,
        reject_on_overflow: true,
        kill_process_group: true,
    };
    COMMAND_POOL.run(program_str, arguments, timeout, options, || false)
}

/// Signal all in-flight native commands to cancel and wait up to `timeout` for
/// active and retired children to drain.
#[allow(dead_code)]
pub fn quiesce_commands(timeout: Duration) -> bool {
    COMMAND_POOL.quiesce(timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn run_in_pool(
        pool: &CommandPool,
        script: &str,
        timeout: Duration,
        output_limit: usize,
    ) -> io::Result<String> {
        let options = BoundedCommandOptions {
            max_output_bytes: output_limit,
            reject_on_overflow: true,
            kill_process_group: true,
        };
        pool.run("/bin/sh", &["-c", script], timeout, options, || false)
    }

    #[test]
    fn bounded_command_times_out_and_drains_slot() {
        let pool = CommandPool::new(MAX_IN_FLIGHT);
        let started = Instant::now();
        let err = run_in_pool(&pool, "exec sleep 60", Duration::from_millis(150), 64).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(pool.quiesce(Duration::from_secs(2)));
        assert_eq!(pool.in_flight_count(), 0);
    }

    #[test]
    fn bounded_command_eof_does_not_skip_the_exit_deadline() {
        let pool = CommandPool::new(MAX_IN_FLIGHT);
        let err = run_in_pool(
            &pool,
            "exec 1>&-; exec sleep 60",
            Duration::from_millis(150),
            64,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(pool.quiesce(Duration::from_secs(2)));
        assert_eq!(pool.in_flight_count(), 0);
    }

    #[test]
    fn bounded_command_cleans_up_an_inherited_stdout_descendant() {
        let pool = CommandPool::new(MAX_IN_FLIGHT);
        let output = run_in_pool(
            &pool,
            "sleep 60 & printf '%s\\n' \"$!\"; printf '7\\n'; exit 0",
            Duration::from_secs(1),
            64,
        )
        .unwrap();
        let mut lines = output.lines();
        let descendant = lines.next().unwrap().parse::<libc::pid_t>().unwrap();
        assert_eq!(lines.next(), Some("7"));
        assert_eq!(lines.next(), None);
        assert!(pool.quiesce(Duration::from_secs(2)));

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if unsafe { libc::kill(descendant, 0) } != 0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("The inherited-stdout descendant is still running");
    }

    #[test]
    fn bounded_command_accepts_exactly_the_output_limit() {
        let pool = CommandPool::new(MAX_IN_FLIGHT);
        let out = run_in_pool(
            &pool,
            "printf '%4096s' ''",
            Duration::from_secs(1),
            MAX_OUTPUT_BYTES,
        )
        .unwrap();
        assert_eq!(out.len(), MAX_OUTPUT_BYTES);
        assert_eq!(pool.in_flight_count(), 0);
    }

    #[test]
    fn bounded_command_rejects_excess_output_without_waiting_for_exit() {
        let pool = CommandPool::new(MAX_IN_FLIGHT);
        let err = run_in_pool(
            &pool,
            "while :; do printf '1234567890'; done",
            Duration::from_secs(1),
            MAX_OUTPUT_BYTES,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeded"));
        assert!(pool.quiesce(Duration::from_secs(2)));
        assert_eq!(pool.in_flight_count(), 0);
    }

    #[test]
    fn bounded_command_rejects_invalid_utf8_and_nonzero_exit() {
        let pool = CommandPool::new(MAX_IN_FLIGHT);
        let utf8_err = run_in_pool(&pool, r"printf '\377'", Duration::from_secs(1), 64).unwrap_err();
        assert_eq!(utf8_err.kind(), io::ErrorKind::InvalidData);

        let exit_err = run_in_pool(&pool, "exit 7", Duration::from_secs(1), 64).unwrap_err();
        assert_eq!(exit_err.kind(), io::ErrorKind::Other);
        assert_eq!(pool.in_flight_count(), 0);
    }

    #[test]
    fn bounded_command_rejects_zero_timeout_and_excess_limit_before_spawn() {
        let err = run_bounded_command(
            Path::new("/nonexistent-command-deadline-fixture"),
            &[],
            Duration::ZERO,
            64,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        let limit_err = run_bounded_command(
            Path::new("/nonexistent-command-limit-fixture"),
            &[],
            Duration::from_secs(1),
            MAX_OUTPUT_BYTES + 1,
        )
        .unwrap_err();
        assert_eq!(limit_err.kind(), io::ErrorKind::InvalidInput);
    }
}
