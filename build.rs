use std::{collections::BTreeMap, env, fs, io::{Read, Write}, path::PathBuf};

#[path = "src/source/native_build.rs"]
mod native_build;

const MAX_BUNDLED_FONT_BYTES: u64 = 64 * 1024 * 1024;
const BUNDLED_FONT_FILES: &[&str] = &[
    "NotoSansSC-Regular.otf",
    "NotoSansSC-Medium.otf",
    "NotoSansSC-Bold.otf",
    "NotoSerifSC-Regular.otf",
    "NotoSerifSC-Bold.otf",
];
const STARTUP_SUBSET_FILES: &[&str] = &[
    "StartupSansSC-Regular.otf",
    "StartupSansSC-Bold.otf",
];

fn prepare_startup_subsets(output: &std::path::Path) {
    let directory = output.join("fonts");
    fs::create_dir_all(&directory).expect("Create generated font directory");
    for name in STARTUP_SUBSET_FILES {
        let input = format!("assets/fonts/{name}.gz");
        println!("cargo:rerun-if-changed={input}");
        let compressed = fs::File::open(&input).expect("Open a startup subset font source");
        let mut bytes = Vec::new();
        flate2::read::GzDecoder::new(compressed)
            .take(MAX_BUNDLED_FONT_BYTES + 1)
            .read_to_end(&mut bytes)
            .expect("Expand a startup subset font at build time");
        assert!(bytes.len() as u64 <= MAX_BUNDLED_FONT_BYTES,
            "Startup subset font exceeds limit: {name}");
        write_if_changed(&directory.join(name), &bytes)
            .expect("Write generated startup subset font");
    }

    let manifest_path = "assets/fonts/startup-subsets-manifest.json";
    println!("cargo:rerun-if-changed={manifest_path}");
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(manifest_path).expect("Read startup subsets manifest"),
    )
    .expect("Parse startup subsets manifest");
    let entries = manifest["entries"].as_array().expect("Startup subsets entries array");
    let mut code = String::new();
    for (file, const_name) in [
        ("StartupSansSC-Regular.otf.gz", "STARTUP_SANS_REGULAR_RANGES"),
        ("StartupSansSC-Bold.otf.gz", "STARTUP_SANS_BOLD_RANGES"),
    ] {
        let entry = entries
            .iter()
            .find(|item| item["file"].as_str() == Some(file))
            .unwrap_or_else(|| panic!("Missing startup subset manifest entry for {file}"));
        let ranges = entry["ranges"].as_array().expect("Startup subset ranges array");
        code.push_str(&format!("const {const_name}: &[(u32, u32)] = &[\n"));
        for range in ranges {
            let pair = range.as_array().expect("Range pair");
            let start = pair[0].as_u64().expect("Range start") as u32;
            let end = pair[1].as_u64().expect("Range end") as u32;
            code.push_str(&format!("    ({start:#x}, {end:#x}),\n"));
        }
        code.push_str("];\n");
    }
    write_if_changed(&output.join("startup_font_coverage.rs"), code.as_bytes())
        .expect("Write startup font coverage tables");
}

fn prepare_bundled_fonts(output: &std::path::Path) {
    let directory = output.join("fonts");
    fs::create_dir_all(&directory).expect("Create generated font directory");
    let mut meta = String::from("static BUNDLED_FONTS: &[BundledFont] = &[\n");
    for name in BUNDLED_FONT_FILES {
        let input = format!("assets/fonts/{name}.gz");
        println!("cargo:rerun-if-changed={input}");
        let compressed_bytes = fs::metadata(&input)
            .expect("Stat a bundled font source")
            .len() as usize;
        let compressed = fs::File::open(&input).expect("Open a bundled font source");
        let mut bytes = Vec::new();
        flate2::read::GzDecoder::new(compressed)
            .take(MAX_BUNDLED_FONT_BYTES + 1)
            .read_to_end(&mut bytes)
            .expect("Expand a bundled font at build time");
        assert!(bytes.len() as u64 <= MAX_BUNDLED_FONT_BYTES,
            "The bundled font exceeds the font size limit: {name}");
        write_if_changed(&directory.join(name), &bytes)
            .expect("Write a generated font payload");
        let prewarm = matches!(
            *name,
            "NotoSansSC-Regular.otf" | "NotoSansSC-Bold.otf"
        );
        meta.push_str(&format!(
            "    BundledFont {{ file_name: {name:?}, encoded_bytes: {compressed_bytes}, decoded_bytes: {}, prewarm_on_shelf: {prewarm} }},\n",
            bytes.len()
        ));
    }
    meta.push_str("];\n");
    write_if_changed(&output.join("bundled_fonts_meta.rs"), meta.as_bytes())
        .expect("Write bundled font metadata");
}

fn prepare_pinyin_dictionary(output: &std::path::Path) {
    let source = "third_party/kindle-dev-kit/assets/pinyin/dictionary.tsv";
    println!("cargo:rerun-if-changed={source}");
    let raw = fs::read(source).expect("Read bundled pinyin dictionary");
    let mut encoder = flate2::GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), flate2::Compression::best());
    encoder.write_all(&raw).expect("Compress bundled pinyin dictionary");
    let compressed = encoder.finish().expect("Finish compressing bundled pinyin dictionary");
    write_if_changed(&output.join("pinyin-dictionary.tsv.gz"), &compressed)
        .expect("Write compressed pinyin dictionary");
}

fn main() {
    native_build::build();
    println!("cargo:rerun-if-changed=assets/i18n");
    println!("cargo:rerun-if-changed=assets/design-tokens.json");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    prepare_bundled_fonts(&output);
    prepare_startup_subsets(&output);
    prepare_pinyin_dictionary(&output);
    let mut paths: Vec<_> = fs::read_dir("assets/i18n")
        .expect("Read translation directory")
        .map(|entry| entry.expect("Read translation entry").path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
        .collect();
    paths.sort();
    let mut labels = BTreeMap::<String, String>::new();
    for path in paths {
        println!("cargo:rerun-if-changed={}", path.display());
        let entries: BTreeMap<String, String> = serde_json::from_slice(
            &fs::read(&path).expect("Read interface translations"),
        )
        .expect("Parse interface translations");
        for (key, value) in entries {
            if let Some(previous) = labels.insert(key.clone(), value.clone()) {
                assert_eq!(previous, value, "Conflicting translation: {key}");
            }
        }
    }
    write_if_changed(&output.join("translations.json"), &serde_json::to_vec(&labels).expect("Serialize translations"))
        .expect("Write runtime translations");
}

fn write_if_changed(path: &std::path::Path, content: &[u8]) -> std::io::Result<()> {
    // Slint tracks imported generated sources. Identical rewrites would make
    // a subsequent Cargo invocation rebuild this crate unnecessarily.
    match fs::read(path) {
        Ok(existing) if existing == content => Ok(()),
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => fs::write(path, content),
    }
}
