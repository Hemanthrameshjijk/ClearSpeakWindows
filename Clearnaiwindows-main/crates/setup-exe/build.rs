// The ClearSpeak icon and a manifest that makes Windows ask for administrator rights before setup starts, linked into
// the setup exe only (not its test runners, which would then need administrator rights too).
fn main() {
    for f in ["setup.rc", "setup.manifest", "../../app/assets/clearspeak.ico"] {
        println!("cargo:rerun-if-changed={f}");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // gcc links `default-manifest.o` (an asInvoker manifest) into every exe, found on its start-file path. Our resource
    // object takes that name in a folder put first on the path (-B) for the setup exe only, so it is the one manifest.
    let res_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("setup-res");
    std::fs::create_dir_all(&res_dir).unwrap();
    let out = res_dir.join("default-manifest.o");
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let ok = std::process::Command::new("windres")
        .current_dir(&dir)
        .args(["--input", "setup.rc", "--output-format=coff", "--output"])
        .arg(&out)
        .status()
        .is_ok_and(|s| s.success());
    // Without the manifest the exe would run without administrator rights: that must stop the build.
    assert!(ok, "windres could not compile setup.rc");
    println!("cargo:rustc-link-arg-bin=clearspeak-setup=-B{}/", res_dir.display().to_string().replace('\\', "/"));
}
