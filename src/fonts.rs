//! Incremental registration of externally staged, read-only mapped bundled fonts.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, atomic::{AtomicBool, Ordering}},
};

use anyhow::{Context, Result, bail, ensure};
use slint::{ComponentHandle, fontique_010::fontique};

use crate::ui::{AppWindow, Theme};

pub const STARTUP_FONT_FAMILY: &str = "BiliComics Startup";
const SHELF_FONT_PREWARM_BYTES: usize = 512 * 1024;

struct BundledFont {
    file_name: &'static str,
    encoded_bytes: usize,
    decoded_bytes: usize,
    prewarm_on_shelf: bool,
}

include!(concat!(env!("OUT_DIR"), "/bundled_fonts_meta.rs"));

#[cfg(unix)]
struct MappedFont {
    ptr: *mut libc::c_void,
    len: usize,
}

#[cfg(unix)]
// SAFETY: the mapping is PROT_READ + MAP_PRIVATE and immutable for its lifetime.
unsafe impl Send for MappedFont {}
#[cfg(unix)]
unsafe impl Sync for MappedFont {}

#[cfg(unix)]
impl AsRef<[u8]> for MappedFont {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: ptr is a valid read-only mmap of `len` bytes until Drop.
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
    }
}

#[cfg(unix)]
impl Drop for MappedFont {
    fn drop(&mut self) {
        // SAFETY: ptr and len came from a successful libc::mmap call.
        unsafe {
            let _ = libc::munmap(self.ptr, self.len);
        }
    }
}

#[cfg(unix)]
impl MappedFont {
    fn open(path: &Path, expected_len: usize, prewarm: bool) -> Result<Self> {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

        ensure!(expected_len > 0, "Bundled font has zero expected length");
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .with_context(|| format!("Open external font {}", path.display()))?;
        let meta = file.metadata().context("Inspect external font metadata")?;
        ensure!(meta.is_file(), "External font must be a regular file");
        ensure!(
            meta.len() == expected_len as u64,
            "External font size mismatch for {} (expected {}, found {})",
            path.display(),
            expected_len,
            meta.len()
        );
        // SAFETY: fd is a live regular file of exact length `expected_len`.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                expected_len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("Map external font {}", path.display()));
        }
        if prewarm {
            let advise_len = expected_len.min(SHELF_FONT_PREWARM_BYTES);
            // SAFETY: [ptr, ptr + advise_len) lies within the live mapping.
            unsafe {
                let _ = libc::madvise(ptr, advise_len, libc::MADV_WILLNEED);
            }
        }
        Ok(Self { ptr, len: expected_len })
    }
}

#[cfg(not(unix))]
struct MappedFont(Vec<u8>);

#[cfg(not(unix))]
impl AsRef<[u8]> for MappedFont {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

#[cfg(not(unix))]
impl MappedFont {
    fn open(path: &Path, expected_len: usize, _prewarm: bool) -> Result<Self> {
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("Inspect external font {}", path.display()))?;
        ensure!(meta.is_file() && !meta.file_type().is_symlink(), "External font must be a regular file");
        ensure!(meta.len() == expected_len as u64, "External font size mismatch for {}", path.display());
        let bytes = fs::read(path).with_context(|| format!("Read external font {}", path.display()))?;
        ensure!(bytes.len() == expected_len, "External font length changed during read");
        Ok(Self(bytes))
    }
}

fn resolve_font_path(file_name: &str) -> Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(app_dir) = exe.parent()
        && let Some(home_dir) = app_dir.parent()
    {
        let staged = home_dir.join("assets").join("fonts").join(file_name);
        if staged.is_file() {
            return Ok(staged);
        }
    }
    let build_out = Path::new(concat!(env!("OUT_DIR"), "/fonts")).join(file_name);
    if build_out.is_file() {
        return Ok(build_out);
    }
    bail!("Bundled external font is missing: {file_name}")
}

type FontBytes = Arc<dyn AsRef<[u8]> + Send + Sync>;

pub struct PreparedFont {
    index: usize,
    bytes: FontBytes,
}

#[derive(Default)]
pub struct Fonts {
    faces: Vec<FontBytes>,
    registered: usize,
    sans_family: Option<String>,
    serif_family: Option<String>,
}

impl Fonts {
    /// Valid, uncompressed startup font; usable before any worker is created.
    pub fn bootstrap_bytes() -> &'static [u8] {
        include_bytes!("../assets/fonts/StartupSansSC.otf")
    }

    pub fn register_bootstrap(ui: &AppWindow) -> Result<()> {
        let family = register_family(Arc::new(Self::bootstrap_bytes()))?;
        ensure!(family == STARTUP_FONT_FAMILY, "The startup font family does not match its provenance");
        ui.global::<Theme>().set_ui_font(family.clone().into());
        ui.global::<Theme>().set_serif_font(family.into());
        Ok(())
    }

    /// Compatibility path that prepares the complete bundle on a worker.
    pub fn load() -> Result<Self> {
        let mut fonts = Self::default();
        Self::prepare_faces(&AtomicBool::new(false), |face| fonts.accept(face))?;
        Ok(fonts)
    }

    /// Map external read-only font files without copying into the heap and
    /// asynchronously advise the kernel to prewarm Shelf face headers.
    /// Registration remains ordered and leaves UI families unchanged until finish.
    pub fn prepare_faces(cancelled: &AtomicBool, mut deliver: impl FnMut(PreparedFont) -> Result<()>) -> Result<()> {
        for (index, font) in BUNDLED_FONTS.iter().enumerate() {
            if cancelled.load(Ordering::Acquire) { return Ok(()); }
            let span = crate::performance::enabled().then(crate::performance::Span::start);
            let path = resolve_font_path(font.file_name)?;
            let mapped = MappedFont::open(&path, font.decoded_bytes, font.prewarm_on_shelf)?;
            let bytes: FontBytes = Arc::new(mapped);
            if let Some(span) = span {
                let sample = span.finish();
                // Delivery and event-loop notification are outside this span.
                crate::performance::startup("font-face-prepare", &serde_json::json!({
                    "face_index": index,
                    "encoded_bytes": font.encoded_bytes,
                    "decoded_bytes": font.decoded_bytes,
                    "storage": "mmap-external",
                    "wall_us": sample.wall_us,
                    "cpu_us": sample.cpu_us,
                    "outcome": "prepared",
                }));
            }
            if cancelled.load(Ordering::Acquire) { return Ok(()); }
            deliver(PreparedFont { index, bytes })?;
        }
        Ok(())
    }

    pub fn accept(&mut self, face: PreparedFont) -> Result<()> {
        ensure!(face.index == self.faces.len() && face.index < BUNDLED_FONTS.len(),
            "Bundled font faces arrived out of order");
        self.faces.push(face.bytes);
        Ok(())
    }

    pub fn can_register_next(&self) -> bool {
        self.registered < self.faces.len()
    }

    pub fn registered_count(&self) -> usize {
        self.registered
    }

    pub fn default_bytes(&self) -> &[u8] {
        self.faces[0].as_ref().as_ref()
    }

    /// Register at most one face on the UI thread, then yield to the event loop.
    /// A true result means all faces have been registered.
    pub fn register_next(&mut self) -> Result<bool> {
        let Some(bytes) = self.faces.get(self.registered) else { return Ok(self.registered == BUNDLED_FONTS.len()); };
        let family = register_family(bytes.clone())?;
        if self.registered == 0 { self.sans_family = Some(family.clone()); }
        if self.registered == 3 { self.serif_family = Some(family); }
        self.registered += 1;
        Ok(self.registered == BUNDLED_FONTS.len())
    }

    /// Switch business UI families only after every requested face is available.
    pub fn finish(&self, ui: &AppWindow) -> Result<()> {
        ensure!(self.registered == BUNDLED_FONTS.len(), "Bundled font registration is not complete");
        ui.global::<Theme>().set_ui_font(self.sans_family.as_ref().context("Missing Sans font")?.clone().into());
        ui.global::<Theme>().set_serif_font(self.serif_family.as_ref().context("Missing Serif font")?.clone().into());
        Ok(())
    }

    /// Compatibility path for callers without phased startup.
    pub fn register(&self, ui: &AppWindow) -> Result<()> {
        let mut sans = None;
        let mut serif = None;
        for (index, bytes) in self.faces.iter().enumerate() {
            let family = register_family(bytes.clone())?;
            if index == 0 {
                sans = Some(family.clone());
            }
            if index == 3 {
                serif = Some(family);
            }
        }
        ui.global::<Theme>().set_ui_font(sans.context("Missing Sans font")?.into());
        ui.global::<Theme>().set_serif_font(serif.context("Missing Serif font")?.into());
        Ok(())
    }
}

fn register_family(bytes: FontBytes) -> Result<String> {
    let mut collection = slint::fontique_010::shared_collection();
    let families = collection.register_fonts(fontique::Blob::new(bytes), None);
    families.first().and_then(|(id, _)| collection.family_name(*id))
        .map(str::to_owned).context("Register a bundled font family")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_delivery_is_not_a_complete_registration() {
        let mut fonts = Fonts::default();
        assert!(!fonts.register_next().unwrap());
        assert!(!fonts.can_register_next());
        fonts.accept(PreparedFont { index: 0, bytes: Arc::new(Vec::new()) }).unwrap();
        assert!(fonts.can_register_next());
        assert_eq!(fonts.registered_count(), 0);
    }

    #[test]
    fn an_out_of_order_or_repeated_face_is_rejected_without_replacing_prior_bytes() {
        let mut fonts = Fonts::default();
        assert!(fonts.accept(PreparedFont { index: 1, bytes: Arc::new(vec![2]) }).is_err());
        fonts.accept(PreparedFont { index: 0, bytes: Arc::new(vec![1]) }).unwrap();
        assert!(fonts.accept(PreparedFont { index: 0, bytes: Arc::new(vec![9]) }).is_err());
        assert_eq!(fonts.default_bytes(), &[1]);
        assert_eq!(fonts.faces.len(), 1);
    }

    #[test]
    fn cancellation_before_work_does_not_deliver_any_face() {
        let cancelled = AtomicBool::new(true);
        let mut deliveries = 0;
        Fonts::prepare_faces(&cancelled, |_| { deliveries += 1; Ok(()) }).unwrap();
        assert_eq!(deliveries, 0);
    }

    #[test]
    fn cancellation_after_delivery_stops_remaining_faces() {
        let cancelled = AtomicBool::new(false);
        let mut deliveries = 0;
        Fonts::prepare_faces(&cancelled, |_| {
            deliveries += 1;
            cancelled.store(true, Ordering::Release);
            Ok(())
        }).unwrap();
        assert_eq!(deliveries, 1);
    }

    #[test]
    fn failed_delivery_stops_remaining_faces() {
        let mut deliveries = 0;
        let result = Fonts::prepare_faces(&AtomicBool::new(false), |_| {
            deliveries += 1;
            anyhow::bail!("Rejected font delivery")
        });
        assert!(result.is_err());
        assert_eq!(deliveries, 1);
    }

    #[test]
    fn expanded_faces_match_the_canonical_gzip_sources() {
        use flate2::read::GzDecoder;
        use std::io::Read;

        let canonical: &[&[u8]] = &[
            include_bytes!("../assets/fonts/NotoSansSC-Regular.otf.gz"),
            include_bytes!("../assets/fonts/NotoSansSC-Medium.otf.gz"),
            include_bytes!("../assets/fonts/NotoSansSC-Bold.otf.gz"),
            include_bytes!("../assets/fonts/NotoSerifSC-Regular.otf.gz"),
            include_bytes!("../assets/fonts/NotoSerifSC-Bold.otf.gz"),
        ];
        assert_eq!(canonical.len(), BUNDLED_FONTS.len());
        for (index, (font, compressed)) in BUNDLED_FONTS.iter().zip(canonical).enumerate() {
            let mut original = Vec::new();
            GzDecoder::new(*compressed).take(64 * 1024 * 1024 + 1)
                .read_to_end(&mut original).unwrap();
            assert!(original.len() <= 64 * 1024 * 1024);
            assert_eq!(font.encoded_bytes, compressed.len());
            assert_eq!(font.decoded_bytes, original.len());
            let path = resolve_font_path(font.file_name).unwrap();
            let mapped = MappedFont::open(&path, font.decoded_bytes, false).unwrap();
            assert!(mapped.as_ref() == original.as_slice(), "Expanded font bytes changed at index {index}");
        }
    }

    #[test]
    fn prepared_faces_map_the_external_payloads() {
        let mut deliveries = 0;
        Fonts::prepare_faces(&AtomicBool::new(false), |face| {
            let bytes = face.bytes.as_ref().as_ref();
            assert_eq!(bytes.len(), BUNDLED_FONTS[face.index].decoded_bytes);
            assert!(bytes.starts_with(b"OTTO"));
            deliveries += 1;
            Ok(())
        }).unwrap();
        assert_eq!(deliveries, BUNDLED_FONTS.len());
    }
}
