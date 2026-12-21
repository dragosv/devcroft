//! `add-session-locale`, end to end, against whichever provider row
//! `DEVCROFT_TEST_PROVIDER` selects:
//!
//! - a sandbox whose provider and manifest set no locale gets
//!   `LANG=C.UTF-8`, not the invoking shell's `LANG`;
//! - `status` records where it came from;
//! - a manifest `LANG` that loads replaces it, and one that doesn't fails
//!   `up` at layer `config` before any state exists;
//! - on macOS the locale tables are readable, not writable, and nothing
//!   beside them under `/usr/share` is.
//!
//! On Linux the check isn't implemented (task group 4), so the default
//! isn't applied and a manifest value passes unchecked. The test asserts
//! that, rather than skipping, so a Linux run still says what it saw.
//!
//! This file sets a process-global `LANG`, so it is one test in its own
//! process.

mod common;

use common::for_each_row;
use devcroft::lifecycle::{StatePaths, UpOptions};
use std::process::{Command, Output};

fn exec(name: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .arg("exec")
        .arg(name)
        .arg("--")
        .args(args)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_owned()
}

/// Removes the test's own sandboxes on every exit; `for_each_row` removes
/// only the row's.
struct Gone(Vec<String>);

impl Drop for Gone {
    fn drop(&mut self) {
        for name in &self.0 {
            let _ = devcroft::lifecycle::rm(name);
        }
    }
}

#[test]
fn sessions_get_a_checked_locale_and_never_the_hosts() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }
    // SAFETY: this process runs a single test.
    unsafe {
        std::env::set_var("DEVCROFT_KEEPER_EXE", env!("CARGO_BIN_EXE_devcroft"));
        // The invoking shell's locale, which must not reach a session.
        std::env::set_var("LANG", "ro_RO.UTF-8");
        std::env::remove_var("LC_ALL");
    }
    let macos = cfg!(target_os = "macos");

    for_each_row("session-locale", |fx| {
        // The default, and the host's `LANG` left outside.
        fx.bring_up(&UpOptions::default())
            .unwrap_or_else(|e| panic!("row {}: up failed: {e}", fx.name()));
        let lang = stdout(&exec(fx.sandbox_name(), &["printenv", "LANG"]));
        let status = fx.status().unwrap();
        let recorded = status.session_locale.expect("up records the locale");
        if macos {
            assert_eq!(lang, "C.UTF-8", "row {}", fx.name());
            assert_eq!(recorded.to_string(), "C.UTF-8 (default)");
        } else {
            assert_eq!(lang, "", "row {}: Linux applies no default yet", fx.name());
            assert_eq!(recorded.value, None);
            assert!(recorded.reason.is_some());
        }

        if macos {
            // The tables: readable, not writable, nothing beside them.
            let read = exec(
                fx.sandbox_name(),
                &["cat", "/usr/share/locale/C.UTF-8/LC_CTYPE"],
            );
            assert!(read.status.success(), "{read:?}");
            let write = exec(fx.sandbox_name(), &["touch", "/usr/share/locale/devcroft"]);
            assert!(!write.status.success(), "{write:?}");
            let sibling = exec(fx.sandbox_name(), &["ls", "/usr/share/i18n"]);
            assert!(!sibling.status.success(), "{sibling:?}");
        }

        let with_lang = |suffix: &str, lang: &str| {
            let mut manifest = fx.manifest();
            manifest.sandbox.name = format!("{}{suffix}", fx.sandbox_name());
            manifest.env.vars.insert("LANG".to_owned(), lang.to_owned());
            manifest
        };
        let missing = with_lang("x", "xx_YY.UTF-8");
        let loads = with_lang("r", "ro_RO.UTF-8");
        let _gone = Gone(vec![
            missing.sandbox.name.clone(),
            loads.sandbox.name.clone(),
        ]);
        for m in [&missing, &loads] {
            let paths = StatePaths::new(&m.sandbox.name).unwrap();
            let _ = std::fs::remove_dir_all(&paths.root);
            let _ = std::fs::remove_file(&paths.lifecycle_lock);
        }

        // A value that doesn't load: refused at layer `config`, before any
        // state exists.
        let orig_manifest =
            std::fs::read_to_string(fx.project_root().join("devcroft.toml")).unwrap();
        std::fs::write(
            fx.project_root().join("devcroft.toml"),
            format!("{orig_manifest}\n[env.vars]\nLANG = \"xx_YY.UTF-8\"\n"),
        )
        .unwrap();
        common::approve_checkout(fx.project_root());
        let refused = fx.bring_up_with(&missing, &UpOptions::default());
        if macos {
            let err = refused
                .expect_err("an unloadable LANG must fail up")
                .to_string();
            assert!(err.starts_with("config: "), "{err}");
            assert!(err.contains("manifest:env.vars.LANG"), "{err}");
            assert!(
                !StatePaths::new(&missing.sandbox.name)
                    .unwrap()
                    .meta
                    .exists(),
                "a refused manifest leaves no sandbox behind"
            );
        } else {
            assert!(refused.is_ok(), "Linux can't check a locale yet");
        }

        // A value that loads replaces the default.
        std::fs::write(
            fx.project_root().join("devcroft.toml"),
            format!("{orig_manifest}\n[env.vars]\nLANG = \"ro_RO.UTF-8\"\n"),
        )
        .unwrap();
        common::approve_checkout(fx.project_root());
        fx.bring_up_with(&loads, &UpOptions::default())
            .unwrap_or_else(|e| panic!("row {}: up with ro_RO failed: {e}", fx.name()));
        assert_eq!(
            stdout(&exec(&loads.sandbox.name, &["printenv", "LANG"])),
            "ro_RO.UTF-8"
        );
        std::fs::write(fx.project_root().join("devcroft.toml"), &orig_manifest).unwrap();
        common::approve_checkout(fx.project_root());
    });
}
