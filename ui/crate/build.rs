use std::{collections::{BTreeMap, HashMap}, env, fs, path::PathBuf};

use kindle_fonts::build_support::{
    emit_kindle_ui_rerun, format_slint_strings_global, write_if_changed,
};

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("Cargo manifest directory"));
    let ui_dir = manifest_dir.parent().expect("UI directory");
    let repo_root = ui_dir.parent().expect("Repository root");
    let i18n_dir = repo_root.join("assets/i18n");
    let design_tokens = repo_root.join("assets/design-tokens.json");
    println!("cargo:rerun-if-changed={}", i18n_dir.display());
    println!("cargo:rerun-if-changed={}", design_tokens.display());

    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    let mut paths: Vec<_> = fs::read_dir(&i18n_dir)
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

    let ordered_entries: Vec<(&str, &str)> = labels
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let translations = format_slint_strings_global("Strings", &ordered_entries);
    write_if_changed(&output.join("strings.slint"), translations.as_bytes())
        .expect("Write generated translations");

    let kindle_ui_dir = repo_root.join("third_party/kindle-dev-kit/ui");
    emit_kindle_ui_rerun(&kindle_ui_dir).expect("Emit rerun-if-changed directives for @kindle-ui");
    let configuration = slint_build::CompilerConfiguration::new()
        .with_include_paths(vec![output])
        .with_library_paths(HashMap::from([("kindle-ui".into(), kindle_ui_dir)]))
        .with_style("fluent".into());
    slint_build::compile_with_config(ui_dir.join("app.slint"), configuration)
        .expect("Compile the application interface");
}
