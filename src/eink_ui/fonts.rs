//! Shared E-ink font loader delegating directly to `kindle_eink_ui::SharedFontBundle`
//! (`/var/local/kindle-shared`, fallback `<data_dir>/shared-fonts`) with single-mmap
//! `SkrifaFace`, `kindle_eink_ui::compute_font_fingerprint`, and tiny 22 KB embedded
//! `StartupSansSC.otf` boot fallback when shared system fonts are not yet installed.

use std::path::{Path, PathBuf};

use kindle_eink_ui::{FontRegistry, SharedFontBundle, compute_font_fingerprint};
use kindle_fonts::shared_store::{DEFAULT_SHARED_ROOT, FONTS_SUBDIR, SharedAssetStore};
use kindle_fonts::{MIN_FULL_CJK_FONT_BYTES, STARTUP_SUBSET_SANS_STEM};

const DEFAULT_SANS_STEM: &str = "NotoSansSC-Regular";
const DEFAULT_SERIF_STEM: &str = "NotoSerifSC-Regular";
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

/// Load Sans (and optional Serif) fonts via `kindle_eink_ui::SharedFontBundle`
/// with zero OTF repacking on warm boots and single `MAP_SHARED` + `MADV_RANDOM`
/// mapping.
///
/// Always returns a usable [`FontRegistry`], falling back to the embedded 22 KB
/// `StartupSansSC.otf` seed if `/var/local/kindle-shared` has not been populated.
pub fn load_shared_fonts(
    data_dir: &Path,
    preferred_shared_root: Option<&Path>,
) -> (FontRegistry, SharedFontReport) {
    if let Some(custom_root) = preferred_shared_root {
        let store = SharedAssetStore::with_min_free_bytes(custom_root, 0);
        let existing_sans = store
            .find_existing_with_min_bytes(
                FONTS_SUBDIR,
                DEFAULT_SANS_STEM,
                "otf",
                MIN_FULL_CJK_FONT_BYTES,
            )
            .ok()
            .flatten()
            .or_else(|| {
                store
                    .find_existing(FONTS_SUBDIR, STARTUP_SUBSET_SANS_STEM, "otf")
                    .ok()
                    .flatten()
            });
        let (sans_path, sans_reused) = if let Some(path) = existing_sans {
            (Some(path), true)
        } else if let Ok(entry) =
            store.ensure_repacked_otf(STARTUP_SUBSET_SANS_STEM, STARTUP_SANS_EMBEDDED)
        {
            (Some(entry.path), entry.reused)
        } else {
            (None, false)
        };
        let serif_path = store
            .find_existing_with_min_bytes(
                FONTS_SUBDIR,
                DEFAULT_SERIF_STEM,
                "otf",
                MIN_FULL_CJK_FONT_BYTES,
            )
            .ok()
            .flatten();
        let serif_reused = serif_path.is_some();

        let bundle = SharedFontBundle::from_paths(
            data_dir,
            custom_root.to_path_buf(),
            sans_path.clone(),
            serif_path.clone(),
        );
        let registry = bundle.build_registry(None);
        let report = SharedFontReport {
            store_root: bundle.store_root,
            sans_path: bundle.sans_path,
            serif_path: bundle.serif_path,
            font_fingerprint: bundle.font_fingerprint,
            sans_reused,
            serif_reused,
            using_fallback: sans_path.is_none(),
        };
        return (registry, report);
    }

    let primary = SharedAssetStore::default();
    let fallback_root = data_dir.join("shared-fonts");
    let fallback = SharedAssetStore::with_min_free_bytes(&fallback_root, 0);

    let had_sans = primary
        .find_existing_with_min_bytes(
            FONTS_SUBDIR,
            DEFAULT_SANS_STEM,
            "otf",
            MIN_FULL_CJK_FONT_BYTES,
        )
        .ok()
        .flatten()
        .is_some()
        || fallback
            .find_existing_with_min_bytes(
                FONTS_SUBDIR,
                DEFAULT_SANS_STEM,
                "otf",
                MIN_FULL_CJK_FONT_BYTES,
            )
            .ok()
            .flatten()
            .is_some();
    let had_serif = primary
        .find_existing_with_min_bytes(
            FONTS_SUBDIR,
            DEFAULT_SERIF_STEM,
            "otf",
            MIN_FULL_CJK_FONT_BYTES,
        )
        .ok()
        .flatten()
        .is_some()
        || fallback
            .find_existing_with_min_bytes(
                FONTS_SUBDIR,
                DEFAULT_SERIF_STEM,
                "otf",
                MIN_FULL_CJK_FONT_BYTES,
            )
            .ok()
            .flatten()
            .is_some();

    let bundle = SharedFontBundle::load_from_shared_store_with_startup_fallback(
        data_dir,
        DEFAULT_SANS_STEM,
        DEFAULT_SERIF_STEM,
        Some(STARTUP_SANS_EMBEDDED),
    );
    let registry = bundle.build_registry(None);
    let fp = if bundle.font_fingerprint != 0 {
        bundle.font_fingerprint
    } else {
        compute_font_fingerprint(&[bundle.sans_path.as_deref(), bundle.serif_path.as_deref()])
    };
    let report = SharedFontReport {
        store_root: if bundle.sans_path.is_some() {
            bundle.store_root
        } else {
            PathBuf::from(DEFAULT_SHARED_ROOT)
        },
        sans_path: bundle.sans_path.clone(),
        serif_path: bundle.serif_path.clone(),
        font_fingerprint: fp,
        sans_reused: had_sans,
        serif_reused: had_serif,
        using_fallback: bundle.sans_path.is_none(),
    };
    (registry, report)
}
