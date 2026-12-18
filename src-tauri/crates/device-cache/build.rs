fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        build_device_cache();
    }
    println!("cargo:rerun-if-changed=src/DeviceCache.swift");
}

// CryptoKit runs in the app. There is no interpreter, external credential
// process or helper IPC at runtime.
fn build_device_cache() {
    use std::{env, path::PathBuf, process::Command};
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        _ => panic!("unsupported macOS architecture"),
    };
    let sdk = Command::new("xcrun")
        .args(["--sdk", "macosx", "--show-sdk-path"])
        .output()
        .expect("macOS SDK");
    assert!(sdk.status.success());
    let sdk = std::str::from_utf8(&sdk.stdout).unwrap().trim();
    let status = Command::new("xcrun")
        .args([
            "--sdk",
            "macosx",
            "swiftc",
            "-sdk",
            sdk,
            "-target",
            &format!("{arch}-apple-macosx11.0"),
            "-O",
            "-parse-as-library",
            "-emit-library",
            "-static",
            "-module-name",
            "CFDeviceCache",
            "src/DeviceCache.swift",
            "-o",
        ])
        .arg(out.join("libcfdevicecache.a"))
        .status()
        .expect("Swift compiler");
    assert!(status.success(), "CryptoKit compilation failed");
    println!("cargo:rustc-link-search=native={}", out.display());
    let compiler = Command::new("xcrun")
        .args(["--find", "swiftc"])
        .output()
        .unwrap();
    assert!(compiler.status.success());
    let compiler = std::path::Path::new(std::str::from_utf8(&compiler.stdout).unwrap().trim());
    let support = compiler
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("lib/swift/macosx");
    println!("cargo:rustc-link-search=native={}", support.display());
    println!("cargo:rustc-link-search=native={sdk}/usr/lib/swift");
    println!("cargo:rustc-link-lib=static=cfdevicecache");
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
}
