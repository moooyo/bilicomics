use super::{
    DeviceControl, DeviceProfile, PlatformCapabilities, PlatformError,
    validate_native_launch_approval,
};
use kindle_hw::powerd_props::{
    POWERD_SERVICE, PowerdLipcTransport, PowerdPropError, PowerdProps,
};
use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Linux's stable fb_var_screeninfo layout consists of forty 32-bit words.
/// Visible resolution and panning offsets are checked without writing display state.
#[repr(C)]
struct FramebufferInfo {
    words: [u32; 40],
}

pub(super) struct NativeControl {
    get_property: Option<PathBuf>,
    set_property: Option<PathBuf>,
    native_viewport: (u32, u32),
}

impl NativeControl {
    pub fn new(profile: DeviceProfile) -> Result<Self, PlatformError> {
        validate_native_launch_approval(profile)?;
        let expected = profile.native_framebuffer_size();
        let native_viewport = validate_framebuffer(expected)?;
        eprintln!(
            "bilicomics: native display geometry: expected={}x{}, actual={}x{}, offset=0,0, scale=2",
            expected.0, expected.1, native_viewport.0, native_viewport.1,
        );
        Ok(Self {
            get_property: find_command("lipc-get-prop"),
            set_property: find_command("lipc-set-prop"),
            native_viewport,
        })
    }

    fn powerd(&self) -> PowerdProps<&Self> {
        PowerdProps::new(self)
    }
}

impl PowerdLipcTransport for &NativeControl {
    type Error = PlatformError;

    fn get_powerd_raw(&self, property: &str) -> Result<String, Self::Error> {
        let program = self
            .get_property
            .as_deref()
            .ok_or(PlatformError::Unsupported("lipc"))?;
        run_command(program, &[POWERD_SERVICE, property])
    }

    fn set_powerd_int(&self, property: &str, value: i32) -> Result<(), Self::Error> {
        let program = self
            .set_property
            .as_deref()
            .ok_or(PlatformError::Unsupported("lipc"))?;
        run_command(
            program,
            &["-i", POWERD_SERVICE, property, &value.to_string()],
        )?;
        Ok(())
    }
}

fn map_powerd_error(error: PowerdPropError<PlatformError>) -> PlatformError {
    match error {
        PowerdPropError::Transport(inner) => inner,
        PowerdPropError::NonNumeric { .. } => {
            PlatformError::Operation("powerd returned a nonnumeric value".into())
        }
        PowerdPropError::OutOfRange { property, .. } => PlatformError::InvalidValue(match property {
            kindle_hw::powerd_props::PROP_FL_INTENSITY => "brightness must be between 0 and 24",
            kindle_hw::powerd_props::PROP_AMBER_LEVEL => "warmth must be between 0 and 24",
            _ => "battery percentage must be in 0..=100",
        }),
    }
}

impl DeviceControl for NativeControl {
    fn native_viewport(&self) -> Option<(u32, u32)> {
        Some(self.native_viewport)
    }

    fn capabilities(&self) -> PlatformCapabilities {
        let writable = self.set_property.is_some();
        PlatformCapabilities {
            brightness: writable && self.get_property.is_some(),
            warmth: writable && self.get_property.is_some(),
            keep_awake: writable,
            // These require additional reviewed backend interfaces.
            hardware_inversion: false,
            pen: false,
            explicit_refresh: false,
        }
    }

    fn brightness(&self) -> Result<u8, PlatformError> {
        self.powerd().brightness().map_err(map_powerd_error)
    }

    fn set_brightness(&self, value: u8) -> Result<(), PlatformError> {
        self.powerd()
            .set_brightness(value)
            .map_err(map_powerd_error)
    }

    fn warmth(&self) -> Result<u8, PlatformError> {
        self.powerd().warmth().map_err(map_powerd_error)
    }

    fn set_warmth(&self, value: u8) -> Result<(), PlatformError> {
        self.powerd().set_warmth(value).map_err(map_powerd_error)
    }

    fn battery_percentage(&self) -> Result<u8, PlatformError> {
        self.powerd().battery_percentage().map_err(map_powerd_error)
    }

    fn set_inverted(&self, _: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("hardware_inversion"))
    }

    fn reset_idle_timer(&self) -> Result<(), PlatformError> {
        self.powerd().reset_idle_timer().map_err(map_powerd_error)
    }
}

fn validate_framebuffer(expected: (u32, u32)) -> Result<(u32, u32), PlatformError> {
    let file = OpenOptions::new().read(true).open("/dev/fb0")?;
    let mut information = FramebufferInfo { words: [0; 40] };
    // SAFETY: FBIOGET_VSCREENINFO copies the Linux fb_var_screeninfo structure
    // into an aligned 160-byte writable buffer. It does not retain the pointer.
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            0x4600,
            &mut information as *mut FramebufferInfo,
        )
    };
    if result == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    validate_framebuffer_info(&information, expected)
}

fn validate_framebuffer_info(
    information: &FramebufferInfo,
    expected: (u32, u32),
) -> Result<(u32, u32), PlatformError> {
    let actual = (information.words[0], information.words[1]);
    if actual != expected {
        return Err(PlatformError::GeometryMismatch { expected, actual });
    }
    let offset = (information.words[4], information.words[5]);
    if offset != (0, 0) {
        return Err(PlatformError::FramebufferOffset { actual: offset });
    }
    Ok(actual)
}

pub(super) fn find_command(name: &str) -> Option<PathBuf> {
    ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        .into_iter()
        .map(|directory| Path::new(directory).join(name))
        .find(|path| path.is_file())
}

const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
const COMMAND_OUTPUT_LIMIT: usize = 4096;

fn run_command(program: &Path, arguments: &[&str]) -> Result<String, PlatformError> {
    super::command::run_bounded_command(
        program,
        arguments,
        COMMAND_TIMEOUT,
        COMMAND_OUTPUT_LIMIT,
    )
    .map_err(|error| match error.kind() {
        io::ErrorKind::TimedOut => PlatformError::Operation("LIPC operation timed out".into()),
        io::ErrorKind::WouldBlock => {
            PlatformError::Operation("LIPC command capacity is exhausted".into())
        }
        io::ErrorKind::InvalidData | io::ErrorKind::Other => {
            PlatformError::Operation(format!("LIPC operation failed: {error}"))
        }
        _ => error.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framebuffer_info(size: (u32, u32), offset: (u32, u32)) -> FramebufferInfo {
        let mut information = FramebufferInfo { words: [0; 40] };
        information.words[0] = size.0;
        information.words[1] = size.1;
        information.words[2] = size.0;
        information.words[3] = size.1 * 2;
        information.words[4] = offset.0;
        information.words[5] = offset.1;
        information
    }

    #[test]
    fn each_profile_requires_its_exact_framebuffer_geometry() {
        for profile in [
            DeviceProfile::Paperwhite5,
            DeviceProfile::Paperwhite6,
            DeviceProfile::Scribe,
            DeviceProfile::Scribe2025,
        ] {
            let expected = profile.native_framebuffer_size();
            assert_eq!(
                validate_framebuffer_info(&framebuffer_info(expected, (0, 0)), expected).unwrap(),
                expected,
            );
        }
    }

    #[test]
    fn paperwhite6_accepts_native_visible_size_and_rejects_the_design_canvas() {
        let expected = DeviceProfile::Paperwhite6.native_framebuffer_size();
        // The virtual framebuffer is taller than the visible display.
        let information = framebuffer_info((1272, 1696), (0, 0));
        assert_eq!(validate_framebuffer_info(&information, expected).unwrap(), (1272, 1696));

        let information = framebuffer_info((1264, 1680), (0, 0));
        let error = validate_framebuffer_info(&information, expected).unwrap_err();
        assert!(matches!(
            error,
            PlatformError::GeometryMismatch {
                expected: (1272, 1696),
                actual: (1264, 1680),
            },
        ));
    }

    #[test]
    fn nonzero_framebuffer_offsets_are_refused() {
        for offset in [(1, 0), (0, 1696)] {
            let information = framebuffer_info((1272, 1696), offset);
            assert!(matches!(
                validate_framebuffer_info(&information, (1272, 1696)),
                Err(PlatformError::FramebufferOffset { actual }) if actual == offset,
            ));
        }
    }
}
