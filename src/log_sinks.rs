//! Bounded production log sink multiplexer and startup priority helpers for
//! `kindle-launcher-helper`.
//!
//! Thin BiliComics facade over [`kindle_hw::log_sinks`] supplying BiliComics's
//! power-events exit tag (`_bilicomics_log_sink_exit`).

use std::path::Path;

use anyhow::Result;

pub use kindle_hw::log_sinks::{LOG_BYTE_LIMIT, boost_startup_priority, restore_normal_priority};

const EXIT_EVENT_TAG: &str = "_bilicomics_log_sink_exit";

/// Serve both `launcher` and `application` production log FIFOs in a single
/// session-leader process with 1 MiB rotation/quota enforcement and non-blocking
/// overflow draining.
pub fn serve_logs(lock_dir: &Path, logs_dir: &Path, header: &str) -> Result<()> {
    kindle_hw::log_sinks::serve_logs(lock_dir, logs_dir, header, EXIT_EVENT_TAG)
        .map_err(anyhow::Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reexports_shared_log_sink_constants_and_priority_helpers() {
        assert_eq!(LOG_BYTE_LIMIT, 1024 * 1024);
        boost_startup_priority();
        restore_normal_priority();
    }
}
