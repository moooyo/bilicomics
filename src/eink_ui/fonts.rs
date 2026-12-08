//! Shared E-ink font loader using `kindle_fonts::SharedAssetStore`
//! (`/var/local/kindle-shared`, fallback `<data_dir>/shared-fonts`),
//! `MmapSharedAsset` (`MADV_RANDOM`), and `kindle_eink_ui::FontRegistry` (`SkrifaFace`).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kindle_eink_ui::{FontRegistry, SkrifaFace};
use kindle_fonts::shared_store::{DEFAULT_SHARED_ROOT, MmapSharedAsset, SharedAssetStore};

const STARTUP_SANS_EMBEDDED: &[u8] =
    include_bytes!("../../third_party/kindle-dev-kit/assets/fonts/StartupSansSC.otf");

/// Summary of the shared fonts resolved and mapped for this session.
#[derive(Clone, Debug, Default)]
pub struct SharedFontReport {
    pub store_root: PathBuf,
    pub sans_path: Option<PathBuf>,
    pub serif_path: Option<PathBuf>,
    pub sans_reused: bool,
    pub serif_reused: bool,
    pub using_fallback: bool,
}

/// Load Sans (and optional Serif) fonts through `SharedAssetStore` into a
/// `kindle_eink_ui::FontRegistry` backed by `MmapSharedAsset` (`MADV_RANDOM`)
/// and `SkrifaFace`.
///
/// Always returns a usable [`FontRegistry`] (falling back gracefully to the
/// embedded `StartupSansSC.otf` seed or `FallbackFont` if external fonts are absent).
pub fn load_shared_fonts(
    data_dir: &Path,
    preferred_shared_root: Option<&Path>,
) -> (FontRegistry, SharedFontReport) {
    let mut registry = FontRegistry::new_fallback();
    let fallback_root = data_dir.join("shared-fonts");
    let primary_root = preferred_shared_root
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SHARED_ROOT));

    let mut report = SharedFontReport {
        store_root: primary_root.clone(),
        using_fallback: true,
        ..SharedFontReport::default()
    };

    // 1. Resolve Sans font (full NotoSansSC if staged, else embedded StartupSansSC seed).
    let sans_candidate = find_staged_font_bytes("NotoSansSC-Regular.otf")
        .map(|bytes| ("NotoSansSC-Regular", bytes))
        .unwrap_or_else(|| ("StartupSansSC", STARTUP_SANS_EMBEDDED.to_vec()));

    if let Some((used_root, path, reused, face)) =
        install_and_map_face(&primary_root, &fallback_root, sans_candidate.0, &sans_candidate.1)
    {
        registry.set_sans(Arc::new(face));
        report.store_root = used_root;
        report.sans_path = Some(path);
        report.sans_reused = reused;
        report.using_fallback = false;
    } else if let Ok(face) = SkrifaFace::from_bytes(Arc::from(STARTUP_SANS_EMBEDDED), 0) {
        registry.set_sans(Arc::new(face));
        report.using_fallback = false;
    }

    // 2. Optionally resolve Serif font (NotoSerifSC-Regular.otf) if staged on device.
    if let Some(serif_bytes) = find_staged_font_bytes("NotoSerifSC-Regular.otf")
        && let Some((_, path, reused, face)) =
            install_and_map_face(&primary_root, &fallback_root, "NotoSerifSC-Regular", &serif_bytes)
    {
        registry.set_serif(Arc::new(face));
        report.serif_path = Some(path);
        report.serif_reused = reused;
    }

    (registry, report)
}

fn install_and_map_face(
    primary_root: &Path,
    fallback_root: &Path,
    stem: &str,
    raw_bytes: &[u8],
) -> Option<(PathBuf, PathBuf, bool, SkrifaFace)> {
    let stores = [
        SharedAssetStore::new(primary_root),
        SharedAssetStore::with_min_free_bytes(fallback_root, 0),
    ];
    for store in stores {
        let Ok(entry) = store.ensure_repacked_otf(stem, raw_bytes) else {
            continue;
        };
        // Verify read-only MAP_SHARED + MADV_RANDOM mapping via MmapSharedAsset.
        if MmapSharedAsset::open(&entry.path, true).is_err() {
            continue;
        }
        if let Ok(face) = SkrifaFace::from_file(&entry.path, 0) {
            return Some((store.root().to_path_buf(), entry.path, entry.reused, face));
        }
    }
    None
}

fn find_staged_font_bytes(file_name: &str) -> Option<Vec<u8>> {
    let mut candidate_dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = std::env::var_os("BILICOMICS_FONT_CACHE_DIR").filter(|v| !v.is_empty()) {
        candidate_dirs.push(PathBuf::from(dir));
    }
    if let Some(home) = std::env::var_os("BILICOMICS_HOME").filter(|v| !v.is_empty()) {
        candidate_dirs.push(PathBuf::from(home).join("assets").join("fonts"));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(app_dir) = exe.parent()
        && let Some(home_dir) = app_dir.parent()
    {
        candidate_dirs.push(home_dir.join("assets").join("fonts"));
    }
    candidate_dirs.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets").join("fonts"));

    for dir in candidate_dirs {
        let plain = dir.join(file_name);
        if plain.is_file()
            && let Ok(bytes) = fs::read(&plain)
            && !bytes.is_empty()
        {
            return Some(bytes);
        }
        let gz = dir.join(format!("{file_name}.gz"));
        if gz.is_file()
            && let Ok(file) = fs::File::open(&gz)
        {
            let mut decoded = Vec::new();
            if flate2::read::GzDecoder::new(file)
                .take(32 * 1024 * 1024)
                .read_to_end(&mut decoded)
                .is_ok()
                && !decoded.is_empty()
            {
                return Some(decoded);
            }
        }
    }
    None
}
