//! `exclude-swift-from-standard-build`: the standard build has no native
//! Swift provider. `provider = "swift"` fails closed at layer `config`
//! without running the host's `swift` or `xcrun`, `init` never writes it,
//! and the help text never offers it.
//!
//! Needs no provider and no backend: every refusal here happens before
//! either is reached, which is the property under test.

#![cfg(not(feature = "research-swift-provider"))]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("devcroft-noswift-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// A directory of `swift`, `xcrun` and `xcode-select` stand-ins that each
/// leave a marker file when run.
fn marker_bin(root: &Path) -> (PathBuf, PathBuf) {
    let bin = root.join("marker-bin");
    let marks = root.join("marks");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&marks).unwrap();
    for name in ["swift", "xcrun", "xcode-select"] {
        let path = bin.join(name);
        std::fs::write(
            &path,
            format!("#!/bin/sh\n: > '{}/{name}'\nexit 0\n", marks.display()),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (bin, marks)
}

fn run(cwd: &Path, bin: Option<&Path>, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_devcroft"));
    cmd.args(args).current_dir(cwd);
    if let Some(bin) = bin {
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.env("PATH", format!("{}:{path}", bin.display()));
    }
    cmd.output().unwrap()
}

fn swift_package(dir: &Path) {
    std::fs::write(
        dir.join("Package.swift"),
        "// swift-tools-version:5.9\nimport PackageDescription\n\
         let package = Package(name: \"x\")\n",
    )
    .unwrap();
    // The strongest case for the native provider: an unguarded Apple-only
    // import and an Apple bundle artifact.
    std::fs::create_dir_all(dir.join("Sources/x")).unwrap();
    std::fs::write(dir.join("Sources/x/main.swift"), "import AppKit\n").unwrap();
    std::fs::write(dir.join("Info.plist"), "<plist/>").unwrap();
}

#[test]
fn provider_swift_fails_closed_at_layer_config_without_running_the_host_toolchain() {
    let dir = scratch("refuse");
    swift_package(&dir);
    let name = format!("noswift{}", std::process::id());
    std::fs::write(
        dir.join("devcroft.toml"),
        format!("[sandbox]\nname = \"{name}\"\n[env]\nprovider = \"swift\"\n"),
    )
    .unwrap();
    let (bin, marks) = marker_bin(&dir);

    for args in [&["up"][..], &["doctor"], &["exec", "--", "true"]] {
        let out = run(&dir, Some(&bin), args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        // Exit code 2 is layer `config` (the error contract).
        assert!(
            stderr.contains("provider `swift` is not in this build"),
            "{args:?} must name the exclusion; got: {stderr}"
        );
        assert!(
            stderr.contains("nix") && stderr.contains("flox"),
            "{args:?} must name the closure-tier alternatives; got: {stderr}"
        );
    }

    let ran: Vec<_> = std::fs::read_dir(&marks)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert!(ran.is_empty(), "the host toolchain ran: {ran:?}");
    let state = devcroft::lifecycle::StatePaths::new(&name).unwrap();
    assert!(
        !state.root.exists(),
        "state was created at {}",
        state.root.display()
    );
    assert!(!dir.join(".devcroft").exists(), "project state was created");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn swift_aliases_stay_unknown() {
    let dir = scratch("alias");
    for alias in ["swiftpm", "spm"] {
        std::fs::write(
            dir.join("devcroft.toml"),
            format!("[sandbox]\nname = \"x\"\n[env]\nprovider = \"{alias}\"\n"),
        )
        .unwrap();
        let out = run(&dir, None, &["up"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{alias}: {stderr}");
        assert!(
            stderr.contains(&format!("unknown provider `{alias}`")),
            "{alias}: {stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_on_a_bare_swift_package_never_writes_swift_and_says_what_to_do() {
    let dir = scratch("init");
    swift_package(&dir);
    let (bin, marks) = marker_bin(&dir);

    let out = run(&dir, Some(&bin), &["init"]);
    assert!(out.status.success(), "{out:?}");
    let text = std::fs::read_to_string(dir.join("devcroft.toml")).unwrap();
    let (manifest, _) = devcroft::config::parse(&text).unwrap();
    assert_eq!(manifest.env.provider, "flox");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("no native Swift provider") && stdout.contains("flox init"),
        "init must say why and how to set up a supported provider; got {stdout:?}"
    );
    assert_eq!(
        std::fs::read_dir(&marks).unwrap().count(),
        0,
        "init ran the host toolchain"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn help_never_offers_swift() {
    let dir = scratch("help");
    for args in [&["--help"][..], &["help"], &["init", "--help"]] {
        let out = run(&dir, None, args);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !text.to_lowercase().contains("swift"),
            "{args:?} mentions swift:\n{text}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
