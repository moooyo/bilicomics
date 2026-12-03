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
            spawn_startup_page_cache_prewarm();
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

/// Hint the Linux page cache to pre-read the main executable and primary startup
/// fonts while `launch.sh` finishes native supervision and display takeover.
#[cfg(target_os = "linux")]
fn spawn_startup_page_cache_prewarm() {
    use std::{
        fs::OpenOptions,
        os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
        path::Path,
    };

    const MAX_PREWARM_BYTES: u64 = 64 * 1024 * 1024;
    const PRIMARY_FONTS: &[&str] = &[
        "NotoSansSC-Regular.otf",
        "NotoSansSC-Bold.otf",
        "NotoSerifSC-Bold.otf",
    ];

    fn advise_regular_file(path: &Path) {
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
        else {
            return;
        };
        let Ok(meta) = file.metadata() else {
            return;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_PREWARM_BYTES {
            return;
        }
        // SAFETY: `file` owns an open regular file descriptor; POSIX_FADV_WILLNEED
        // is a read-only kernel page-cache hint and errors are ignored.
        unsafe {
            let _ = libc::posix_fadvise(file.as_raw_fd(), 0, meta.len() as libc::off_t, libc::POSIX_FADV_WILLNEED);
        }
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(app_dir) = exe.parent().map(std::path::Path::to_path_buf) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("prewarm".into())
        .spawn(move || {
            advise_regular_file(&app_dir.join("bilicomics"));
            if let Some(home_dir) = app_dir.parent() {
                let fonts_dir = home_dir.join("assets").join("fonts");
                for font in PRIMARY_FONTS {
                    advise_regular_file(&fonts_dir.join(font));
                }
            }
        });
}

#[cfg(not(target_os = "linux"))]
fn spawn_startup_page_cache_prewarm() {}
