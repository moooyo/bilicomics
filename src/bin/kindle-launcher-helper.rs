//! Lightweight standalone helper for Kindle launcher pre-UI roles.
//!
//! Keeps D-Bus power observation, pre-takeover display/portrait sampling, and
//! private sidecar publication out of the main Slint UI executable so `launch.sh`
//! never spawns the multi-megabyte font/UI binary during startup or resume.

use anyhow::{Context, Result, bail};
use bilicomics::platform::{self, DeviceProfile};
use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("kindle-launcher-helper: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string().map_err(|_| anyhow::anyhow!("Invalid helper argument")))
        .collect::<Result<Vec<_>>>()?;
    match args.as_slice() {
        [flag] if flag == "--relay-power-events" => {
            bilicomics::power_events::relay_native_power_events()
        }
        [flag, rest @ ..] if flag == "--capture-native-display" => {
            let profile = parse_kindle_device(rest)?;
            let record = platform::capture_native_display_record(profile)
                .context("Capture the owning launcher's native display state")?;
            println!("{record}");
            Ok(())
        }
        [flag, rest @ ..] if flag == "--probe-native-portrait-framebuffer" => {
            let profile = parse_kindle_device(rest)?;
            let record = platform::native_portrait_framebuffer_record(profile)
                .context("Observe read-only native portrait metadata")?;
            println!("{record}");
            Ok(())
        }
        [flag, home, data, cache, ready_file] if flag == "--warm-app-cache" => {
            let _ = bilicomics::app_cache::prepare_and_warm_cache(
                std::path::Path::new(home),
                std::path::Path::new(data),
                std::path::Path::new(cache),
                Some(std::path::Path::new(ready_file)),
            )?;
            Ok(())
        }
        [flag, lock_dir, logs_dir, header] if flag == "--serve-logs" => {
            bilicomics::log_sinks::serve_logs(
                std::path::Path::new(lock_dir),
                std::path::Path::new(logs_dir),
                header,
            )
        }
        _ => bail!("Unsupported launcher helper arguments"),
    }
}

fn parse_kindle_device(rest: &[String]) -> Result<DeviceProfile> {
    let profile = match rest {
        [k, d, value] if k == "--kindle" && d == "--device" => value.as_str(),
        [d, value, k] if d == "--device" && k == "--kindle" => value.as_str(),
        _ => bail!("Native launcher helper requires --kindle --device PROFILE"),
    };
    DeviceProfile::parse(profile)
        .filter(|parsed| parsed.id() == profile)
        .context("Unknown native launcher device profile")
}
