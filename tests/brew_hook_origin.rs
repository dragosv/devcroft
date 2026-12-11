//! `add-brew-package-layer` task 4.11, end to end: `status` names a
//! lifecycle hook as the origin of a formula the hook installed, and
//! "unknown" for one a session installed. The record lives in the state
//! directory, which a session can't write, and a hook's own output can't
//! stand in for the keeper's line: the hook below prints a forged, empty
//! claim first, and the attribution must survive it.
//!
//! Needs `research-brew`, macOS (`brew` on Linux exits 3 until task group
//! 7), a writable `/opt/zb` and the network. It skips, saying which, when
//! one is missing.

#![cfg(feature = "research-brew")]

mod common;

use common::for_each_row;
use devcroft::lifecycle::{StatePaths, UpOptions, read_meta};
use std::process::{Command, Output};

struct Removed(String);

impl Drop for Removed {
    fn drop(&mut self) {
        let _ = devcroft::lifecycle::rm(&self.0);
    }
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn status_names_the_hook_for_what_it_installed_and_unknown_otherwise() {
    if !cfg!(target_os = "macos") {
        eprintln!("skipping: brew on Linux exits 3 until task group 7");
        return;
    }
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Seatbelt support");
        return;
    }
    // SAFETY: this process runs a single test.
    unsafe {
        std::env::set_var("DEVCROFT_KEEPER_EXE", env!("CARGO_BIN_EXE_devcroft"));
    }
    let bin = env!("CARGO_BIN_EXE_devcroft");

    for_each_row("brewhook", |fx| {
        let manifest = fx.project_root().join("devcroft.toml");
        let toml = std::fs::read_to_string(&manifest).unwrap();
        let forged = devcroft::brew_prefix::HOOK_INSTALLS_LINE;
        std::fs::write(
            &manifest,
            format!("{toml}\n[hooks]\npost_create = \"echo '{forged}[]'; brew install hello\"\n"),
        )
        .unwrap();
        let name = fx.sandbox_name().to_string();
        let paths = StatePaths::new(&name).unwrap();
        let _ = std::fs::remove_dir_all(&paths.root);
        let _ = std::fs::remove_file(&paths.lifecycle_lock);
        let _cleanup = Removed(name.clone());

        if let Err(e) = fx.bring_up(&UpOptions::default()) {
            let log = std::fs::read_to_string(&paths.log).unwrap_or_default();
            if log.contains("brew's hosts") || log.contains("brew needs") {
                eprintln!(
                    "row {}: skipping: brew's hosts are unreachable: {log}",
                    fx.name()
                );
                return;
            }
            panic!("row {}: up failed: {e}\nlog: {log}", fx.name());
        }
        if read_meta(&paths.meta)
            .ok()
            .flatten()
            .and_then(|m| m.brew_prefix)
            .is_none()
        {
            eprintln!(
                "row {}: skipping: no brew prefix (is /opt/zb writable by this user?)",
                fx.name()
            );
            return;
        }
        let in_project = |args: &[&str]| -> Output {
            Command::new(bin)
                .current_dir(fx.project_root())
                .args(args)
                .output()
                .unwrap()
        };

        let tree = in_project(&["exec", &name, "--", "brew", "install", "tree"]);
        assert!(tree.status.success(), "session install: {}", text(&tree));

        // The record is out of the session's reach.
        let record = paths.root.join(devcroft::brew_prefix::HOOK_RECORD);
        let forge = in_project(&[
            "exec",
            &name,
            "--",
            "sh",
            "-c",
            &format!("echo '[[\"tree\",\"2.3.2\"]]' > '{}'", record.display()),
        ]);
        assert!(
            !forge.status.success(),
            "a session must not write {}: {}",
            record.display(),
            text(&forge)
        );

        let status = text(&in_project(&["status"]));
        let line = |formula: &str| {
            status
                .lines()
                .find(|l| l.starts_with(&format!("brew: {formula} ")))
                .unwrap_or_else(|| panic!("status lists no {formula}: {status}"))
                .to_string()
        };
        assert!(
            line("hello").ends_with("(installed by: a lifecycle hook)"),
            "the hook's install, despite its forged empty claim: {status}"
        );
        assert!(
            line("tree").ends_with("(installed by: unknown)"),
            "the session's install: {status}"
        );
    });
}
