use sha2::{Digest, Sha256};
use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("..");
    let patch = root.join("patches/libkrun-vsock-host-half-close.patch");
    let reset_patch = root.join("patches/libkrun-macos-reset-exit.patch");
    let backpressure_patch = root.join("patches/libkrun-vsock-host-backpressure.patch");
    let hardening_patch = root.join("patches/libkrun-vsock-hardening.patch");
    let source = root.join("artifacts/libkrun-source");
    println!("cargo:rerun-if-changed={}", patch.display());
    println!("cargo:rerun-if-changed={}", reset_patch.display());
    println!("cargo:rerun-if-changed={}", backpressure_patch.display());
    println!("cargo:rerun-if-changed={}", hardening_patch.display());
    println!(
        "cargo:rerun-if-changed={}",
        root.join("build_helper.py").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        source.join("Cargo.toml").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        source.join(".git/HEAD").display()
    );
    println!("cargo:rerun-if-changed={}", source.join("src").display());
    let verification = Command::new("python3")
        .arg(root.join("build_helper.py"))
        .arg("--prepare-only")
        .output()
        .expect("run source provenance verification");
    assert!(
        verification.status.success(),
        "prepare libkrun with build_helper.py: {}",
        String::from_utf8_lossy(&verification.stderr)
    );
    let linux_filter = root.join("libkrun/resources/seccomp-aarch64.json");
    println!("cargo:rerun-if-changed={}", linux_filter.display());
    let filter_hash = format!("{:x}", Sha256::digest(fs::read(linux_filter).unwrap()));
    println!("cargo:rustc-env=DEVCROFT_KRUN_LINUX_FILTER_SHA256={filter_hash}");
    let hash = format!("{:x}", Sha256::digest(fs::read(patch).unwrap()));
    println!("cargo:rustc-env=DEVCROFT_KRUN_PATCH_SHA256={hash}");
    let reset_hash = format!("{:x}", Sha256::digest(fs::read(reset_patch).unwrap()));
    println!("cargo:rustc-env=DEVCROFT_KRUN_RESET_PATCH_SHA256={reset_hash}");
    let backpressure_hash = format!(
        "{:x}",
        Sha256::digest(fs::read(backpressure_patch).unwrap())
    );
    println!("cargo:rustc-env=DEVCROFT_KRUN_BACKPRESSURE_PATCH_SHA256={backpressure_hash}");
    let hardening_hash = format!("{:x}", Sha256::digest(fs::read(hardening_patch).unwrap()));
    println!("cargo:rustc-env=DEVCROFT_KRUN_HARDENING_PATCH_SHA256={hardening_hash}");
}
