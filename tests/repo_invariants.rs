//! Executable repository policy, architecture, visual, and domain invariants.
//!
//! Rules that previously lived only as unstructured prose in AGENTS.md are
//! enforced here as compile-time exhaustiveness checks, typed assertions,
//! static Slint/Rust structural lints, and repository hygiene checks so that
//! `cargo test` catches regressions mechanically.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bilicomics::domain::{ImageIndex, PageDescriptor};
use bilicomics::native_presentation::NativePortraitDirection;
use bilicomics::platform::{ReaderRefreshScene, RefreshKind, RefreshReason, RefreshScheduler};
use bilicomics::reader::{FitMode, ReaderCore, ReaderSettings, SpatialDither, Viewport};
use bilicomics::source::{BiliClient, PurchaseRequest};
use image::{GrayImage, Luma};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn collect_files(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|s| s.to_str()) == Some(ext) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn contains_cjk(text: &str) -> bool {
    text.chars().any(|ch| matches!(ch as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF))
}

fn extract_brace_block<'a>(source: &'a str, marker: &str) -> &'a str {
    let start = source
        .find(marker)
        .unwrap_or_else(|| panic!("expected marker `{marker}` not found"));
    let brace_open = source[start..]
        .find('{')
        .map(|i| start + i)
        .unwrap_or_else(|| panic!("expected opening brace after `{marker}`"));
    let mut depth = 0usize;
    for (offset, ch) in source[brace_open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &source[brace_open..=brace_open + offset];
                }
            }
            _ => {}
        }
    }
    panic!("unclosed brace block after `{marker}`");
}

#[test]
fn fit_mode_enum_exposes_exact_four_named_fits() {
    let all = [
        FitMode::Original,
        FitMode::Page,
        FitMode::Height,
        FitMode::Width,
    ];
    for fit in all {
        // Exhaustive match prevents silently adding/renaming fit variants.
        let key = match fit {
            FitMode::Original => "original",
            FitMode::Page => "page",
            FitMode::Height => "height",
            FitMode::Width => "width",
        };
        assert_eq!(fit.as_str(), key);
        assert_eq!(FitMode::parse(key), Some(fit));
    }
    assert_eq!(FitMode::parse("contain"), None);
    assert_eq!(FitMode::parse("stretch"), None);
}

#[test]
fn spatial_dither_is_mutually_exclusive_defaults_to_bayer8_and_never_layers_with_y4() {
    // Exhaustive match enforces the exact three mutually exclusive CPU modes.
    for mode in [
        SpatialDither::Off,
        SpatialDither::Bayer8,
        SpatialDither::FloydSteinberg,
    ] {
        let (expected_key, expected_serde) = match mode {
            SpatialDither::Off => ("off", "\"off\""),
            SpatialDither::Bayer8 => ("bayer8", "\"bayer8_v1\""),
            SpatialDither::FloydSteinberg => ("floyd_steinberg", "\"floyd_steinberg_q8_v1\""),
        };
        assert_eq!(mode.key(), expected_key);
        assert_eq!(serde_json::to_string(&mode).unwrap(), expected_serde);

        let settings = ReaderSettings {
            dither: true,
            hardware_dither: true,
            spatial_dither: Some(mode),
            fast_mode: false,
            ..ReaderSettings::default()
        };
        assert!(
            !settings.uses_hardware_dither(),
            "product SpatialDither::{mode:?} must never layer with hardware Y4"
        );
    }

    let defaults = ReaderSettings::default();
    assert_eq!(defaults.spatial_dither, Some(SpatialDither::Bayer8));
    assert!(!defaults.hardware_dither);
    assert!(!defaults.fast_mode);
}

#[test]
fn fast_reading_mode_uses_fast_du_without_periodic_clearing_or_y4() {
    let fast_settings = ReaderSettings {
        fast_mode: true,
        dither: true,
        hardware_dither: true,
        spatial_dither: None,
        ..ReaderSettings::default()
    };
    assert!(
        !fast_settings.uses_hardware_dither(),
        "fast reading mode must never enable hardware Y4"
    );

    let mut scheduler = RefreshScheduler::default();
    scheduler.set_reader_interval(6).unwrap();
    for step in 0..24 {
        let plan = scheduler
            .plan_with_scene(
                RefreshReason::ReaderTurn,
                Duration::from_secs(step),
                ReaderRefreshScene::FastContent,
            )
            .expect("fast turn must emit a refresh plan");
        assert_eq!(
            plan.kind,
            RefreshKind::Fast,
            "fast content turns must stay on nonflashing DU without periodic full clears"
        );
    }

    // Overlays must never receive fast binary content DU routing.
    let overlay_plan = scheduler
        .plan_with_scene(
            RefreshReason::Content,
            Duration::from_secs(30),
            ReaderRefreshScene::FastOverlay,
        )
        .expect("overlay must emit a non-fast plan");
    assert_ne!(overlay_plan.kind, RefreshKind::Fast);
    assert_ne!(overlay_plan.kind, RefreshKind::FastFull);
}

#[test]
fn automatic_orientation_is_upright_upside_down_only_and_manual_rotations_preserved() {
    // Exhaustive match prevents re-introducing 4-way automatic rotation.
    for direction in [NativePortraitDirection::Up, NativePortraitDirection::Down] {
        match direction {
            NativePortraitDirection::Up | NativePortraitDirection::Down => {}
        }
    }

    for valid in [0u16, 90, 180, 270] {
        let settings = ReaderSettings {
            rotation: valid,
            ..ReaderSettings::default()
        };
        assert!(settings.validate().is_ok(), "rotation {valid} must be valid");
    }
    for invalid in [45u16, 135, 360] {
        let settings = ReaderSettings {
            rotation: invalid,
            ..ReaderSettings::default()
        };
        assert!(
            settings.validate().is_err(),
            "rotation {invalid} must be rejected"
        );
    }
}

#[test]
fn no_automatic_brightness_anywhere_and_manual_controls_retained() {
    let root = repo_root();
    let forbidden = ["auto_brightness", "auto-brightness", "AutoBrightness"];
    for (dir, ext) in [("src", "rs"), ("ui", "slint")] {
        for path in collect_files(&root.join(dir), ext) {
            let content = fs::read_to_string(&path).unwrap();
            for needle in forbidden {
                assert!(
                    !content.contains(needle),
                    "forbidden automatic-brightness symbol `{needle}` found in {}",
                    path.display()
                );
            }
        }
    }

    let reader_slint = fs::read_to_string(root.join("ui/reader.slint")).unwrap();
    assert!(reader_slint.contains("in-out property <int> brightness;"));
    assert!(reader_slint.contains("in-out property <int> warmth;"));
    assert!(reader_slint.contains("brightness-committed("));
    assert!(reader_slint.contains("warmth-committed("));
}

#[test]
fn shared_kindle_visual_rules_inputs_and_switches_are_rectangular() {
    let root = repo_root();

    // Text/search inputs must use rectangular borders with zero corner radius.
    let catalog = fs::read_to_string(root.join("ui/catalog.slint")).unwrap();
    let search_field = extract_brace_block(&catalog, "component CatalogSearchField");
    assert!(
        search_field.contains("border-width:"),
        "CatalogSearchField must retain a rectangular border"
    );
    assert!(
        !search_field.contains("border-radius"),
        "CatalogSearchField must use zero corner radius (no border-radius)"
    );

    // Two-state switches must use rectangular tracks and square thumbs.
    let account = fs::read_to_string(root.join("ui/account.slint")).unwrap();
    let switch_block = extract_brace_block(&account, "switch := Rectangle");
    assert!(
        !switch_block.contains("border-radius"),
        "two-state switch track and thumb must use zero corner radius"
    );
    let thumb_block = extract_brace_block(switch_block, "Rectangle {");
    assert!(
        thumb_block.contains("width: 22px; height: 22px;")
            || thumb_block.contains("height: self.width;"),
        "two-state switch thumb must be square: {thumb_block}"
    );
}

#[test]
fn startup_feedback_and_immersive_reader_ui_invariants() {
    let root = repo_root();

    let startup = fs::read_to_string(root.join("ui/startup.slint")).unwrap();
    assert!(
        startup.contains("WaitingIndicator"),
        "StartupScreen must render a bounded WaitingIndicator activity animation"
    );

    let reader = fs::read_to_string(root.join("ui/reader.slint")).unwrap();
    assert!(
        reader.contains("export component ReaderDirectoryScreen"),
        "chapter directory must remain a full-screen view component"
    );
    let reader_screen = extract_brace_block(&reader, "export component ReaderScreen");
    assert!(
        reader_screen.contains("width: root.width;")
            && reader_screen.contains("height: root.height;"),
        "immersive ReaderScreen must render page artwork across the full viewport"
    );
    assert!(
        !reader.contains("page-overview") && !reader.contains("PageOverview"),
        "removed page-overview feature must not reappear in ui/reader.slint"
    );
}

#[test]
fn architecture_layers_remain_separated() {
    let root = repo_root();
    let rules: &[(&str, &[&str])] = &[
        (
            "src/source",
            &[
                "slint",
                "crate::platform",
                "crate::reader",
                "crate::store",
                "crate::app",
            ],
        ),
        (
            "src/store",
            &[
                "slint",
                "reqwest",
                "crate::source",
                "crate::platform",
                "crate::app",
            ],
        ),
        (
            "src/store.rs",
            &[
                "slint",
                "reqwest",
                "crate::source",
                "crate::platform",
                "crate::app",
            ],
        ),
        (
            "src/reader",
            &["reqwest", "crate::source", "crate::store", "crate::app"],
        ),
        (
            "src/reader.rs",
            &["reqwest", "crate::source", "crate::store", "crate::app"],
        ),
        (
            "src/platform",
            &["reqwest", "crate::source", "crate::store", "crate::app"],
        ),
        (
            "src/demo.rs",
            &[
                "reqwest",
                "crate::source::client",
                "crate::source::payments",
                "crate::platform",
            ],
        ),
    ];

    for &(target, forbidden) in rules {
        let path = root.join(target);
        let files = if path.is_file() {
            vec![path]
        } else {
            collect_files(&path, "rs")
        };
        assert!(!files.is_empty(), "expected Rust files under {target}");
        for file in files {
            let content = fs::read_to_string(&file).unwrap();
            for (line_no, line) in content.lines().enumerate() {
                let trimmed = line.trim_start();
                if !trimmed.starts_with("use ") {
                    continue;
                }
                for &needle in forbidden {
                    assert!(
                        !trimmed.contains(needle),
                        "layer boundary violation in {}:{}: `{trimmed}` imports forbidden `{needle}`",
                        file.display(),
                        line_no + 1
                    );
                }
            }
        }
    }
}

#[test]
fn chinese_interface_copy_lives_in_localization_resources() {
    let root = repo_root();

    for slint_file in collect_files(&root.join("ui"), "slint") {
        let content = fs::read_to_string(&slint_file).unwrap();
        assert!(
            !contains_cjk(&content),
            "hardcoded CJK copy found in {}; move UI copy to assets/i18n/",
            slint_file.display()
        );
    }

    for rs_file in collect_files(&root.join("src"), "rs") {
        let rel = rs_file.strip_prefix(&root).unwrap().to_string_lossy();
        if rel == "src/fonts.rs" {
            // Font glyph probe samples for CJK fallback verification.
            continue;
        }
        let content = fs::read_to_string(&rs_file).unwrap();
        assert!(
            !contains_cjk(&content),
            "CJK characters found in {rel}; keep Rust source/comments in English and UI copy in assets/i18n/"
        );
    }

    assert!(
        !collect_files(&root.join("assets/i18n"), "json").is_empty(),
        "assets/i18n must contain localization resources"
    );
}

#[test]
fn repository_secret_hygiene_and_provenance_intact() {
    let root = repo_root();

    let gitignore = fs::read_to_string(root.join(".gitignore")).unwrap();
    for entry in ["/.secrets/", "*.session.json", "/data/", "/demo-data/"] {
        assert!(
            gitignore.lines().any(|line| line.trim() == entry),
            ".gitignore must protect `{entry}`"
        );
    }

    // Required license/provenance files and unpublished crate metadata.
    let cargo_toml = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert!(
        cargo_toml.contains("publish = false"),
        "Cargo.toml must keep `publish = false` until a release is selected"
    );
    for required in [
        "Cargo.lock",
        "THIRD_PARTY_NOTICES.md",
        "packaging/kindle/README.md",
        "docs/research/aidoku-spatial-dither-20261116/LICENSE.AIDOKU",
        "docs/research/aidoku-spatial-dither-20261116/UPSTREAM_FILES.json",
        "docs/research/aidoku-startup-20261117/LICENSE.AIDOKU",
        "docs/research/aidoku-startup-20261117/UPSTREAM_FILES.json",
        "docs/research/aidoku-startup-sequence-20261117/LICENSE.AIDOKU",
        "docs/research/aidoku-startup-sequence-20261117/UPSTREAM_FILES.json",
        "docs/research/aidoku-native-library-entry-20261117/LICENSE.AIDOKU",
        "docs/research/aidoku-native-library-entry-20261117/UPSTREAM_FILES.json",
    ] {
        assert!(
            root.join(required).is_file(),
            "required provenance/packaging file missing: {required}"
        );
    }

    // Scan non-test Rust, UI, and script files for accidentally committed secrets.
    let secret_markers = [
        "-----BEGIN PRIVATE KEY-----",
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----BEGIN OPENSSH PRIVATE KEY-----",
    ];
    for (dir, ext) in [("src", "rs"), ("ui", "slint"), ("scripts", "py"), ("scripts", "sh")] {
        for path in collect_files(&root.join(dir), ext) {
            let content = fs::read_to_string(&path).unwrap();
            for marker in secret_markers {
                assert!(
                    !content.contains(marker),
                    "private key material `{marker}` found in {}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn uiux_baseline_manifests_match_committed_files() {
    let root = repo_root();
    let baselines_dir = root.join("docs/uiux/baselines");
    assert!(baselines_dir.is_dir(), "docs/uiux/baselines must exist");

    let mut checked_manifests = 0usize;
    for entry in fs::read_dir(&baselines_dir).unwrap().flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let manifest_path = dir.join("manifest.json");
        if !manifest_path.is_file() {
            continue;
        }
        checked_manifests += 1;
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap())
                .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", manifest_path.display()));
        if let Some(files) = value.get("repository_files").and_then(|v| v.as_array()) {
            for item in files {
                let rel = item["path"].as_str().expect("manifest entry path");
                let expected_bytes = item["bytes"].as_u64().expect("manifest entry bytes");
                let target = dir.join(rel);
                let meta = fs::metadata(&target).unwrap_or_else(|_| {
                    panic!("frozen baseline file missing: {}", target.display())
                });
                assert_eq!(
                    meta.len(),
                    expected_bytes,
                    "frozen baseline file mutated: {}",
                    target.display()
                );
            }
        }
    }
    assert!(
        checked_manifests >= 2,
        "expected at least 2 manifest-backed UI/UX baselines"
    );
}

#[test]
fn legacy_spatial_dither_precedence_and_defaults_stay_consistent() {
    // Ablation failure-mode guard: legacy `spatial_dither: None` with `dither: true`
    // and `hardware_dither: false` must NOT silently degrade to `Off`, and
    // deserializing legacy JSON without `spatial_dither` defaults to `Some(Bayer8)`.
    let migrated: ReaderSettings = serde_json::from_str(r#"{"dither": true}"#).unwrap();
    assert_eq!(migrated.spatial_dither, Some(SpatialDither::Bayer8));
    assert!(!migrated.uses_hardware_dither());
    assert_eq!(migrated.effective_spatial_dither(), Some(SpatialDither::Bayer8));

    let disabled: ReaderSettings = serde_json::from_str(r#"{"dither": false}"#).unwrap();
    assert_eq!(disabled.effective_spatial_dither(), Some(SpatialDither::Off));
    assert!(!disabled.uses_hardware_dither());

    let legacy_y4 = ReaderSettings {
        spatial_dither: None,
        dither: true,
        hardware_dither: true,
        fast_mode: false,
        ..ReaderSettings::default()
    };
    assert!(legacy_y4.uses_hardware_dither());
    assert_eq!(legacy_y4.effective_spatial_dither(), None);

    let legacy_sw_off = ReaderSettings {
        spatial_dither: None,
        dither: false,
        hardware_dither: true,
        fast_mode: false,
        ..ReaderSettings::default()
    };
    assert!(!legacy_sw_off.uses_hardware_dither());
}

#[test]
fn named_fit_modes_render_exact_viewport_geometry() {
    // Ablation failure-mode guard: verify rendered pixel placement directly
    // through ReaderCore for all four named fits (Original, Page, Height, Width)
    // so callers cannot drift from fit_geometry semantics.
    let render = |sw: u32, sh: u32, vw: u32, vh: u32, fit: FitMode| {
        let index = ImageIndex {
            episode_id: "inv-ep".into(),
            revision: "inv-rev".into(),
            images: vec![PageDescriptor {
                id: "p0".into(),
                index: 0,
                width: sw,
                height: sh,
            }],
            ..Default::default()
        };
        let settings = ReaderSettings {
            fit,
            landscape_spread: false,
            dither: false,
            spatial_dither: Some(SpatialDither::Off),
            ..ReaderSettings::default()
        };
        let mut core = ReaderCore::new(index, settings).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("page.png");
        GrayImage::from_pixel(sw, sh, Luma([0])).save(&img_path).unwrap();
        let frame = core
            .render(
                &img_path,
                Viewport {
                    width: vw,
                    height: vh,
                    scale_factor: 1.0,
                },
            )
            .unwrap();
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (vw, vh, 0u32, 0u32);
        for (i, px) in frame.rgba.chunks_exact(4).enumerate() {
            if px[0] < 255 {
                let x = i as u32 % frame.width;
                let y = i as u32 / frame.width;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
        (max_x - min_x + 1, max_y - min_y + 1)
    };

    // Original keeps small source at native size, centered.
    assert_eq!(render(40, 60, 100, 120, FitMode::Original), (40, 60));
    // Original shrinks large source proportionally.
    assert_eq!(render(200, 120, 100, 120, FitMode::Original), (100, 60));
    // Page stretches both axes independently to fill viewport.
    assert_eq!(render(40, 80, 100, 100, FitMode::Page), (100, 100));
    // Height fits height uniformly and crops horizontal overflow (fills full width).
    assert_eq!(render(200, 100, 100, 100, FitMode::Height), (100, 100));
    // Height leaves horizontal whitespace when narrower than viewport.
    assert_eq!(render(50, 200, 100, 100, FitMode::Height), (25, 100));
    // Width fits width uniformly and crops vertical overflow (fills full height).
    assert_eq!(render(100, 200, 100, 100, FitMode::Width), (100, 100));
    // Width leaves vertical whitespace when shorter than viewport.
    assert_eq!(render(200, 50, 100, 100, FitMode::Width), (100, 25));
}

#[test]
fn purchase_safety_public_api_and_uncertain_delivery_guards() {
    // Ablation failure-mode guard: ensure purchase submission APIs remain pub
    // from bilicomics::source and uncertain delivery states remain unresolved
    // in the account journal rather than optimistically completing.
    let _buy_ep = BiliClient::buy_episode;
    let _buy_acct = BiliClient::buy_episode_for_account;
    let _req_type: Option<PurchaseRequest> = None;

    let account_rs = fs::read_to_string(repo_root().join("src/app/account.rs")).unwrap();
    let unresolved = extract_brace_block(&account_rs, "fn unresolved(&self) -> bool");
    for required_state in ["\"submitting\"", "\"unknown\"", "\"acknowledged\""] {
        assert!(
            unresolved.contains(required_state),
            "PurchaseIntent::unresolved must preserve uncertain state {required_state}"
        );
    }
}
