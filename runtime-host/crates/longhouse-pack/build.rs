//! Compile only the original pack's encoder. A separate lockfile keeps the old
//! zstd-sys out of the Rust dependency graph (and away from untrusted input).
//! Resolve its source through Cargo so checksums, offline mode and mirrors apply.
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

fn main() {
    println!("cargo:rerun-if-changed=encoder156");
    let metadata = Command::new(env::var_os("CARGO").unwrap())
        .args([
            "metadata",
            "--locked",
            "--format-version=1",
            "--manifest-path=encoder156/Cargo.toml",
        ])
        .output()
        .expect("resolve pack encoder sources");
    assert!(
        metadata.status.success(),
        "{}",
        String::from_utf8_lossy(&metadata.stderr)
    );
    let manifest: serde_json::Value = serde_json::from_slice(&metadata.stdout).unwrap();
    let package = manifest["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "zstd-sys" && p["version"] == "2.0.13+zstd.1.5.6")
        .expect("pinned pack encoder source");
    let lib = Path::new(package["manifest_path"].as_str().unwrap())
        .parent()
        .unwrap()
        .join("zstd/lib");
    let mut build = cc::Build::new();
    build
        .include(&lib)
        .include(lib.join("common"))
        .file("encoder156/encoder.c")
        .define("ZSTD_LEGACY_SUPPORT", "0")
        .define("ZSTD_DISABLE_ASM", "1")
        .define("XXH_PRIVATE_API", "")
        .warnings(false)
        .opt_level(2);
    for dir in ["common", "compress"] {
        let mut files = std::fs::read_dir(lib.join(dir))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "c"))
            .collect::<Vec<_>>();
        files.sort();
        build.files(files);
    }
    // Collapse the C objects before making every symbol except our bridge
    // local. No unprefixed ZSTD_* symbol can interpose on the current decoder.
    let objects = build.compile_intermediates();
    let obj = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("encoder156.o");
    let compiler = build.get_compiler();
    let mut link = compiler.to_command();
    link.args(["-nostdlib", "-r"])
        .args(objects)
        .arg("-o")
        .arg(&obj);
    let apple = env::var("CARGO_CFG_TARGET_VENDOR").unwrap() == "apple";
    if apple {
        link.arg("-Wl,-exported_symbol,_lh_pack_compress_156");
    }
    assert!(link.status().unwrap().success(), "link pack encoder");
    if !apple {
        let tool = compiler
            .to_command()
            .arg("-print-prog-name=objcopy")
            .output()
            .unwrap();
        let status = Command::new(String::from_utf8(tool.stdout).unwrap().trim())
            .arg("--keep-global-symbol=lh_pack_compress_156")
            .arg(&obj)
            .status()
            .unwrap();
        assert!(status.success(), "isolate pack encoder symbols");
    }
    cc::Build::new().object(obj).compile("lh_pack_encoder_156");
}
