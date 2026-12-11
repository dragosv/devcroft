//! `add-brew-package-layer` task 5.5, end to end: `ca-certificates`' own
//! post-install step needs `/usr/bin/security`, so the applet skips it and
//! writes devcroft's trust bundle into the keg's `cert.pem` instead. This
//! installs `curl` from Homebrew's servers inside a deny-default sandbox,
//! then checks that:
//!
//! - the keg's `cert.pem` holds exactly the session's bundle
//!   (`SSL_CERT_FILE`), and the bottle OpenSSL's own `cert.pem` resolves to
//!   it;
//! - the bottle's `curl` completes a real TLS request to an allowed host,
//!   verified by OpenSSL against that bundle, both through `SSL_CERT_FILE`
//!   and through the keg's file alone;
//! - it refuses a certificate the bundle doesn't trust
//!   (`self-signed.badssl.com`, exit 60).
//!
//! The allowed host is `github.com`, not `example.com`. On macOS the
//! session's bundle is rebuilt from `/etc/ssl/cert.pem`, which lacks the
//! root `example.com` chains to (see `docs/known-gaps.md`).
//!
//! Needs `research-brew`, macOS (`brew` on Linux exits 3 until task group
//! 7), a writable `/opt/zb` and the network. It skips, saying which, when
//! one is missing.

#![cfg(feature = "research-brew")]

mod common;

use common::for_each_row;
use devcroft::lifecycle::{StatePaths, UpOptions, read_meta};
use std::path::PathBuf;
use std::process::{Command, Output};

struct Removed(String);

impl Drop for Removed {
    fn drop(&mut self) {
        let _ = devcroft::lifecycle::rm(&self.0);
    }
}

fn exec(name: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .arg("exec")
        .arg(name)
        .arg("--")
        .args(args)
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn the_bottle_curl_trusts_devcrofts_bundle_and_nothing_else() {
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

    for_each_row("brewtls", |fx| {
        let manifest = fx.project_root().join("devcroft.toml");
        let toml = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(
            &manifest,
            format!(
                "{toml}\n[network]\ndefault = \"deny\"\n\
                 allow = [\"github.com\", \"self-signed.badssl.com\"]\n"
            ),
        )
        .unwrap();
        let name = fx.sandbox_name().to_string();
        let paths = StatePaths::new(&name).unwrap();
        let _ = std::fs::remove_dir_all(&paths.root);
        let _ = std::fs::remove_file(&paths.lifecycle_lock);
        let _cleanup = Removed(name.clone());

        fx.bring_up(&UpOptions::default())
            .unwrap_or_else(|e| panic!("row {}: up failed: {e}", fx.name()));
        let Some(prefix) = read_meta(&paths.meta)
            .ok()
            .flatten()
            .and_then(|m| m.brew_prefix)
            .map(PathBuf::from)
        else {
            eprintln!(
                "row {}: skipping: no brew prefix (is /opt/zb writable by this user?)",
                fx.name()
            );
            return;
        };

        let install = exec(&name, &["brew", "install", "curl"]);
        if install.status.code() == Some(3) {
            eprintln!(
                "row {}: skipping: brew's hosts are unreachable: {}",
                fx.name(),
                text(&install)
            );
            return;
        }
        assert!(
            install.status.success(),
            "brew install curl: {}",
            text(&install)
        );
        assert!(
            text(&install).contains("installed ca-certificates"),
            "curl's plan must include ca-certificates: {}",
            text(&install)
        );

        // `env`, not a shell: what a session's process actually receives.
        let session = exec(&name, &["env"]);
        let session_bundle = String::from_utf8_lossy(&session.stdout)
            .lines()
            .find_map(|l| l.strip_prefix("SSL_CERT_FILE="))
            .unwrap_or_default()
            .to_string();
        assert!(
            !session_bundle.is_empty(),
            "the session names no SSL_CERT_FILE: {}",
            text(&session)
        );
        let keg_bundle = prefix.join("etc/ca-certificates/cert.pem");
        assert_eq!(
            std::fs::read(&keg_bundle).unwrap(),
            std::fs::read(&session_bundle).unwrap(),
            "{} must hold the session's bundle",
            keg_bundle.display()
        );
        let openssl_dirs: Vec<PathBuf> = std::fs::read_dir(prefix.join("etc"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("openssl@"))
            })
            .collect();
        assert!(!openssl_dirs.is_empty(), "curl's plan installs no openssl@");
        for dir in openssl_dirs {
            assert_eq!(
                std::fs::canonicalize(dir.join("cert.pem")).unwrap(),
                std::fs::canonicalize(&keg_bundle).unwrap(),
                "{}/cert.pem must resolve to the keg's bundle",
                dir.display()
            );
        }

        let curl = prefix.join("opt/curl/bin/curl");
        let curl = curl.to_str().unwrap();
        let allowed = exec(
            &name,
            &[
                curl,
                "-sS",
                "-v",
                "-o",
                "/dev/null",
                "-w",
                "%{http_code}",
                "https://github.com",
            ],
        );
        let said = text(&allowed);
        assert!(allowed.status.success(), "allowed host: {said}");
        assert!(
            String::from_utf8_lossy(&allowed.stdout) == "200"
                && said.contains("verified via OpenSSL")
                && said.contains(&format!("CAfile: {session_bundle}")),
            "the allowed host must be verified by OpenSSL against the session's bundle: {said}"
        );

        let keg_only = exec(
            &name,
            &[
                "env",
                "-u",
                "SSL_CERT_FILE",
                curl,
                "-sS",
                "-o",
                "/dev/null",
                "-w",
                "%{http_code}",
                "--cacert",
                keg_bundle.to_str().unwrap(),
                "https://github.com",
            ],
        );
        assert!(
            keg_only.status.success() && keg_only.stdout == b"200",
            "the keg's cert.pem alone must verify the allowed host: {}",
            text(&keg_only)
        );

        let untrusted = exec(
            &name,
            &[
                curl,
                "-sS",
                "-o",
                "/dev/null",
                "https://self-signed.badssl.com",
            ],
        );
        match untrusted.status.code() {
            Some(60) => {}
            Some(code @ (5 | 6 | 7 | 28 | 35 | 56)) => eprintln!(
                "row {}: skipping the refusal half: self-signed.badssl.com unreachable \
                 (curl exit {code}): {}",
                fx.name(),
                text(&untrusted)
            ),
            other => panic!(
                "a self-signed certificate must be refused with exit 60, got {other:?}: {}",
                text(&untrusted)
            ),
        }
    });
}
