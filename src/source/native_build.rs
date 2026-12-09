use std::{env, path::PathBuf};

/// Build the pinned Go signing WASM host for the Cargo target without network access.
/// All symmetric/ECDH/PBKDF2/GCM cryptography is implemented in pure Rust + `ring`
/// (eliminating the vendored C Mbed TLS 3.6.7 library).
pub fn build() {
    println!("cargo:rerun-if-changed=src/source/native_build.rs");
    println!("cargo:rerun-if-changed=vendor/bili-protocol/host");
    println!("cargo:rerun-if-changed=vendor/bili-protocol/wasm3");
    println!("cargo:rerun-if-changed=vendor/bili-protocol/cjson");

    // The Rust adapter reports a typed capability error on unsupported platforms.
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if !matches!(target_os.as_str(), "linux" | "macos") {
        return;
    }

    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("Cargo manifest directory"))
        .join("vendor/bili-protocol");
    let wasm_source = root.join("wasm3/source");
    let cjson = root.join("cjson");

    let mut host = cc::Build::new();
    host.std("c99")
        .opt_level(2)
        .warnings(false)
        .include(root.join("host"))
        .include(&wasm_source)
        .include(&cjson)
        .define("BILIWASM_NO_MAIN", None)
        .define("d_m3GuardedMemory", Some("0"))
        .define("d_m3MaxLinearMemoryPages", Some("1024"))
        .flag("-fvisibility=hidden")
        .file(root.join("host/biliwasm.c"))
        .file(cjson.join("cJSON.c"));
    for source in [
        "m3_bind.c",
        "m3_code.c",
        "m3_compile.c",
        "m3_core.c",
        "m3_deterministic.c",
        "m3_env.c",
        "m3_exec.c",
        "m3_function.c",
        "m3_info.c",
        "m3_module.c",
        "m3_parse.c",
        "m3_validate.c",
    ] {
        host.file(wasm_source.join(source));
    }
    host.compile("biliwasm");

    // wasm3 implements the floating-point operations used by the Go module.
    println!("cargo:rustc-link-lib=m");
}
