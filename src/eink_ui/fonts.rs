//! Shared E-ink font loader using `kindle_fonts::SharedAssetStore`
//! (`/var/local/kindle-shared`, fallback `<data_dir>/shared-fonts`),
//! `MmapSharedAsset` (`MADV_RANDOM`), and `kindle_eink_ui::FontRegistry` (`SkrifaFace`).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kindle_eink_ui::{FontRegistry, SkrifaFace};
use kindle_fonts::shared_store::{
    DEFAULT_SHARED_ROOT, FONTS_SUBDIR, MmapSharedAsset, SharedAssetStore,
};

const STARTUP_SANS_EMBEDDED: &[u8] =
    include_bytes!("../../third_party/kindle-dev-kit/assets/fonts/StartupSansSC.otf");

/// Summary of the shared fonts resolved and mapped for this session.
#[derive(Clone, Debug, Default)]
pub struct SharedFontReport {
    pub store_root: PathBuf,
    pub sans_path: Option<PathBuf>,
    pub serif_path: Option<PathBuf>,
    pub font_fingerprint: u64,
    pub sans_reused: bool,
    pub serif_reused: bool,
    pub using_fallback: bool,
}

fn compute_font_fingerprint(sans: Option<&Path>, serif: Option<&Path>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for opt in [sans, serif] {
        match opt {
            Some(p) => {
                feed(p.to_string_lossy().as_bytes());
                let len = fs::metadata(p).map_or(0u64, |m| m.len());
                feed(&len.to_le_bytes());
            }
            None => feed(&[0u8]),
        }
    }
    h
}

/// Fast path: reuse an already-repacked font directly from `SharedAssetStore`
/// (`<root>/fonts/<stem>.*.otf`) via `MADV_RANDOM` mmap without reading or
/// re-hashing multi-megabyte staged font files from `/mnt/us`.
fn find_existing_shared_face(
    roots: &[&Path],
    stem: &str,
) -> Option<(PathBuf, PathBuf, SkrifaFace)> {
    let prefix = format!("{stem}.");
    for root in roots {
        let fonts_dir = root.join(FONTS_SUBDIR);
        let Ok(entries) = fs::read_dir(&fonts_dir) else {
            continue;
        };
        let mut matches: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|name| {
                            name.starts_with(&prefix)
                                && (name.ends_with(".otf") || name.ends_with(".ttf"))
                        })
            })
            .collect();
        matches.sort();
        for path in matches {
            if MmapSharedAsset::open(&path, true).is_ok()
                && let Ok(face) = SkrifaFace::from_file(&path, 0)
            {
                return Some(((*root).to_path_buf(), path, face));
            }
        }
    }
    None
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

    let search_roots = [primary_root.as_path(), fallback_root.as_path()];

    // 1. Resolve Sans font: check SharedAssetStore first (zero-read mmap fast path),
    //    only reading/repacking staged NotoSansSC.otf on first-ever install.
    if let Some((used_root, path, face)) =
        find_existing_shared_face(&search_roots, "NotoSansSC-Regular")
    {
        registry.set_sans(Arc::new(face));
        report.store_root = used_root;
        report.sans_path = Some(path);
        report.sans_reused = true;
        report.using_fallback = false;
    } else {
        let sans_candidate = find_staged_font_bytes("NotoSansSC-Regular.otf")
            .map(|bytes| ("NotoSansSC-Regular", bytes))
            .unwrap_or_else(|| ("StartupSansSC", STARTUP_SANS_EMBEDDED.to_vec()));

        if let Some((used_root, path, reused, face)) = install_and_map_face(
            &primary_root,
            &fallback_root,
            sans_candidate.0,
            &sans_candidate.1,
        ) {
            registry.set_sans(Arc::new(face));
            report.store_root = used_root;
            report.sans_path = Some(path);
            report.sans_reused = reused;
            report.using_fallback = false;
        } else if let Ok(face) = SkrifaFace::from_bytes(Arc::from(STARTUP_SANS_EMBEDDED), 0) {
            registry.set_sans(Arc::new(face));
            report.using_fallback = false;
        }
    }

    // 2. Optionally resolve Serif font: check SharedAssetStore first (zero-read mmap fast path).
    if let Some((_, path, face)) = find_existing_shared_face(&search_roots, "NotoSerifSC-Regular") {
        registry.set_serif(Arc::new(face));
        report.serif_path = Some(path);
        report.serif_reused = true;
    } else if let Some(serif_bytes) = find_staged_font_bytes("NotoSerifSC-Regular.otf")
        && let Some((_, path, reused, face)) =
            install_and_map_face(&primary_root, &fallback_root, "NotoSerifSC-Regular", &serif_bytes)
    {
        registry.set_serif(Arc::new(face));
        report.serif_path = Some(path);
        report.serif_reused = reused;
    }

    report.font_fingerprint =
        compute_font_fingerprint(report.sans_path.as_deref(), report.serif_path.as_deref());
    if report.font_fingerprint != 0 {
        let _ = registry.load_warm_cache(
            &data_dir.join("eink-glyph-cache.bin"),
            report.font_fingerprint,
        );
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
