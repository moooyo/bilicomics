use std::{collections::BTreeMap, env, fs, io::Write, path::PathBuf};

use kindle_fonts::build_support::write_if_changed;

#[path = "src/source/native_build.rs"]
mod native_build;

fn prepare_pinyin_dictionary(output: &std::path::Path) {
    let source = "third_party/kindle-dev-kit/assets/pinyin/dictionary.tsv";
    println!("cargo:rerun-if-changed={source}");
    let raw = fs::read(source).expect("Read bundled pinyin dictionary");
    let mut encoder = flate2::GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), flate2::Compression::best());
    encoder
        .write_all(&raw)
        .expect("Compress bundled pinyin dictionary");
    let compressed = encoder
        .finish()
        .expect("Finish compressing bundled pinyin dictionary");
    write_if_changed(&output.join("pinyin-dictionary.tsv.gz"), &compressed)
        .expect("Write compressed pinyin dictionary");
}

fn main() {
    native_build::build();
    println!("cargo:rerun-if-changed=assets/i18n");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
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
    write_if_changed(
        &output.join("translations.json"),
        &serde_json::to_vec(&labels).expect("Serialize translations"),
    )
    .expect("Write runtime translations");
}
