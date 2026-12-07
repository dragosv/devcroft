//! `[filesystem]` removal verification (`remove-manifest-filesystem` D4 & D5, Task 2.2):
//! after the Phase 1 evidence that no non-empty `filesystem.deny` ever compiled,
//! `[filesystem]` in any form (empty table, `allow = ["."]`, `deny`-only, `allow` + `deny`)
//! is refused at layer `config` with exit code 2 before any provider runs or state is created.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

fn scratch_project(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devcroft-deny-evidence-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(cwd: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", cwd)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn cleanup(dir: &std::path::Path) {
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn legacy_filesystem_table_in_any_form_fails_in_up_and_policy_render() {
    for (tag, extra) in [
        ("empty", "[filesystem]\n"),
        ("allowdot", "[filesystem]\nallow = [\".\"]\n"),
        ("denyonly", "[filesystem]\ndeny = [\"secrets\"]\n"),
        (
            "denyout",
            "[filesystem]\nallow = [\".\"]\ndeny = [\"/opt/outside\"]\n",
        ),
    ] {
        let sandbox = format!("legacyfs{tag}{}", std::process::id());
        let dir = scratch_project(tag);
        std::fs::write(
            dir.join("devcroft.toml"),
            format!("[sandbox]\nname = \"{sandbox}\"\n{extra}"),
        )
        .unwrap();

        for args in [&["up"][..], &["policy", "--render"][..]] {
            let out = run(&dir, args);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(2), "{tag} {args:?}: {stderr}");
            assert!(stderr.contains("config:"), "{tag} {args:?}: {stderr}");
            assert!(stderr.contains("[filesystem]"), "{tag} {args:?}: {stderr}");
            assert!(
                stderr.contains("immutable commit") || stderr.contains("content digest"),
                "{tag} {args:?}: {stderr}"
            );
            for forbidden in [
                "filesystem.allow",
                "filesystem.read",
                "filesystem.deny",
                "devcroft trust",
            ] {
                assert!(
                    !stderr.contains(forbidden),
                    "{tag} {args:?} offered `{forbidden}`: {stderr}"
                );
            }
            assert!(
                !dir.join(".local/share/devcroft").exists(),
                "{tag} {args:?}: state directory created on parse refusal"
            );
        }

        cleanup(&dir);
    }
}
