//! `add-brew-package-layer` tasks 5.3 and 5.4, end to end: a real `up`, a
//! real keeper and a real `brew install jq` from Homebrew's servers inside
//! the sandbox.
//!
//! 5.3: the private `codesign` replaced by one that fails, one that exits 0
//! without signing and a missing one. Each install must exit non-zero, name
//! a file, and leave `brew list` unchanged. The broken binaries are never
//! executed: `jq` is `oniguruma`'s dependent, so the check that fails is on
//! `libonig`, a library.
//!
//! 5.4: an error injected in the dependency (`oniguruma`) after `execute`.
//! The install must exit 1 and leave nothing in `brew list`, nothing on
//! `PATH` and no store entry, and a retry without the seam must succeed.
//! The retry is what caught a real bug: zerobrew relocates and signs a
//! bottle once, when it publishes the store entry, so an entry left by a
//! failed signer made every later install fail.
//!
//! Then tasks 6.3 and 6.4. 6.3: the runtime's redirect library loads in a binary the
//! signer re-signed, and `getpwuid` there answers with the sandbox's user.
//! 6.4: two sessions install at once, and both end complete and verified.
//!
//! Needs `research-brew` and `test-support` (the seams), macOS (the signer
//! and the check are Mach-O only), a writable `/opt/zb` and the network.
//! It skips, saying which, when one is missing.

#![cfg(all(feature = "research-brew", feature = "test-support"))]

mod common;

use common::for_each_row;
use devcroft::lifecycle::{StatePaths, UpOptions, read_meta};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SIGNER_VAR: &str = "DEVCROFT_TEST_BREW_SIGNER";
const FAIL_VAR: &str = "DEVCROFT_TEST_BREW_FAIL";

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

fn entries(dir: &Path) -> usize {
    std::fs::read_dir(dir).map(|rd| rd.count()).unwrap_or(0)
}

#[test]
fn a_broken_signer_or_an_injected_failure_rolls_back_and_a_retry_succeeds() {
    if !cfg!(target_os = "macos") {
        eprintln!("skipping: the signer and the post-install check are macOS only");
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

    for_each_row("brewsign", |fx| {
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
        let store = prefix.join(".zerobrew/store");
        let empty = |what: &str| {
            let list = exec(&name, &["brew", "list"]);
            assert!(list.status.success(), "{what}: brew list: {}", text(&list));
            assert!(
                list.stdout.is_empty(),
                "{what}: brew list must be unchanged (empty), got: {}",
                text(&list)
            );
            assert_eq!(entries(&prefix.join("Cellar")), 0, "{what}: Cellar");
            assert_eq!(
                entries(&prefix.join("bin")),
                0,
                "{what}: {}/bin",
                prefix.display()
            );
            assert_eq!(entries(&store), 0, "{what}: store entries left behind");
            let jq = exec(&name, &["sh", "-c", "command -v jq"]);
            assert!(!jq.status.success(), "{what}: jq is on PATH: {}", text(&jq));
        };

        for mode in ["fail", "noop", "missing"] {
            let out = exec(
                &name,
                &[
                    "env",
                    &format!("{SIGNER_VAR}={mode}"),
                    "brew",
                    "install",
                    "jq",
                ],
            );
            let said = text(&out);
            if out.status.code() == Some(3) {
                eprintln!(
                    "row {}: skipping: brew's hosts are unreachable: {said}",
                    fx.name()
                );
                return;
            }
            assert_eq!(out.status.code(), Some(1), "signer {mode}: {said}");
            assert!(
                said.contains("rolled back") && said.contains("/Cellar/oniguruma/"),
                "signer {mode}: must name the file that failed the check: {said}"
            );
            empty(&format!("signer {mode}"));
        }

        let out = exec(
            &name,
            &[
                "env",
                &format!("{FAIL_VAR}=oniguruma"),
                "brew",
                "install",
                "jq",
            ],
        );
        assert_eq!(out.status.code(), Some(1), "injected: {}", text(&out));
        assert!(
            text(&out).contains("oniguruma: failure injected"),
            "injected: {}",
            text(&out)
        );
        empty("injected failure");

        let retry = exec(&name, &["brew", "install", "jq"]);
        assert!(retry.status.success(), "retry: {}", text(&retry));
        let version = exec(&name, &["jq", "--version"]);
        assert!(
            version.status.success() && text(&version).starts_with("jq-"),
            "retry: jq must run: {}",
            text(&version)
        );
        let list = text(&exec(&name, &["brew", "list"]));
        assert!(
            list.contains("jq ") && list.contains("oniguruma "),
            "retry: brew list: {list}"
        );

        // Task 6.3: the redirect library loads in a binary devcroft's signer
        // re-signed. `bash` links `readline` and `gettext` through the
        // prefix, so relocation rewrote it. `~` with `HOME` unset comes from
        // `getpwuid`; `/bin/sh` is an absolute exec only the redirect
        // resolves; its child reports the sandbox's user.
        let bash = exec(&name, &["brew", "install", "bash"]);
        assert!(bash.status.success(), "brew install bash: {}", text(&bash));
        let bash = prefix.join("opt/bash/bin/bash");
        let bytes = std::fs::read(&bash).unwrap();
        let needle = prefix.join("opt/readline").to_string_lossy().into_owned();
        assert!(
            bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
            "{} must have been relocated to the prefix",
            bash.display()
        );
        let home = String::from_utf8_lossy(&exec(&name, &["env"]).stdout)
            .lines()
            .find_map(|l| l.strip_prefix("HOME="))
            .unwrap_or_default()
            .to_string();
        assert!(!home.is_empty(), "the session names no HOME");
        // From the project root: the test's own cwd isn't in the sandbox's
        // view, and a shell that can't `getcwd` fails before it starts.
        let out = Command::new(env!("CARGO_BIN_EXE_devcroft"))
            .current_dir(fx.project_root())
            .args(["exec", &name, "--", "env", "-u", "HOME"])
            .arg(&bash)
            .args(["-c", "echo tilde=~; /bin/sh -c 'echo user=$(whoami)'"])
            .output()
            .unwrap();
        let said = text(&out);
        assert!(out.status.success(), "relocated bash: {said}");
        assert!(
            said.contains("user=devcroft"),
            "a child of the re-signed bash must see the sandbox's user: {said}"
        );
        assert!(
            said.contains(&format!("tilde={home}")),
            "getpwuid in the re-signed bash must give the sandbox's home {home}: {said}"
        );

        // Task 6.4: two sessions install at once, sharing a formula. Both
        // end complete and verified (an install that fails verification
        // exits 1), and the shared formula is installed exactly once: the
        // second session plans under the lock and sees the first's result.
        let spawn = |formulae: &[&str]| {
            Command::new(env!("CARGO_BIN_EXE_devcroft"))
                .args(["exec", &name, "--", "brew", "install"])
                .args(formulae)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        };
        let a = spawn(&["tree"]);
        let b = spawn(&["tree", "hello"]);
        let (a, b) = (a.wait_with_output().unwrap(), b.wait_with_output().unwrap());
        assert!(a.status.success(), "concurrent install A: {}", text(&a));
        assert!(b.status.success(), "concurrent install B: {}", text(&b));
        let both = format!("{}{}", text(&a), text(&b));
        assert_eq!(
            both.matches("installed tree ").count(),
            1,
            "tree must be installed once and reported already installed once: {both}"
        );
        assert_eq!(
            both.matches("already installed: tree ").count(),
            1,
            "{both}"
        );
        for (cmd, arg) in [("tree", "--version"), ("hello", "--version")] {
            let out = exec(&name, &[cmd, arg]);
            assert!(
                out.status.success(),
                "{cmd} after concurrent installs: {}",
                text(&out)
            );
        }
    });
}
