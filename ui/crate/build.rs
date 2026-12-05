use std::{collections::{BTreeMap, HashMap}, env, fs, path::PathBuf};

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

    let mut translations = String::from("export global Strings {\n");
    for (key, value) in labels {
        translations.push_str(&format!(
            "    out property <string> {}: {};\n",
            key.replace('_', "-"),
            serde_json::to_string(&value).expect("Escape interface text")
        ));
    }
    translations.push_str("}\n");
    write_if_changed(&output.join("strings.slint"), translations.as_bytes())
        .expect("Write generated translations");

    let kindle_ui_dir = repo_root.join("third_party/kindle-dev-kit/ui");
    println!("cargo:rerun-if-changed={}", kindle_ui_dir.display());
    let configuration = slint_build::CompilerConfiguration::new()
        .with_include_paths(vec![output])
        .with_library_paths(HashMap::from([("kindle-ui".into(), kindle_ui_dir)]))
        .with_style("fluent".into());
    slint_build::compile_with_config(ui_dir.join("app.slint"), configuration)
        .expect("Compile the application interface");
}

fn write_if_changed(path: &std::path::Path, content: &[u8]) -> std::io::Result<()> {
    match fs::read(path) {
        Ok(existing) if existing == content => Ok(()),
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => fs::write(path, content),
    }
}
