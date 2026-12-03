//! Lightweight standalone helper for Kindle launcher pre-UI roles.
//!
//! Keeps D-Bus power observation, pre-takeover display/portrait sampling, and
//! private sidecar publication out of the main Slint UI executable so `launch.sh`
//! never spawns the multi-megabyte font/UI binary during startup or resume.

use anyhow::{Context, Result, bail};
use bilicomics::platform::{self, DeviceProfile};
use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(all(feature = "kindle", target_os = "linux"))]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--native-startup-snapshot")) {
        return bilicomics::native_presentation::run_native_startup_snapshot();
    }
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
        [flag, value, rest @ ..] if flag == "--publish-native-portrait-orientation" => {
            let profile = parse_kindle_device(rest)?;
            platform::publish_native_portrait_orientation(profile, value)
                .context("Publish the owning launcher's private portrait sidecar")?;
            println!("PUBLISHED");
            Ok(())
        }
        [flag, rest @ ..] if flag == "--probe-native-portrait-framebuffer" => {
            let profile = parse_kindle_device(rest)?;
            let record = platform::native_portrait_framebuffer_record(profile)
                .context("Observe read-only native portrait metadata")?;
            println!("{record}");
            Ok(())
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
