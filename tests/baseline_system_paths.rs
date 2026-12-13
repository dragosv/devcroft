//! `fix-macos-agent-baseline`: what a session sees of `/etc` on macOS,
//! measured with the coding-agent matrix on 2026-12-06.
//!
//! - **A missing file under `/etc`.** Codex reads
//!   `/etc/codex/requirements.toml` and Crush `/etc/crush/crush.json` if
//!   they exist. `/etc` is a symlink, Seatbelt checks reading it as metadata
//!   on the link, and nothing granted that, so every `/etc/...` path failed
//!   with `EPERM` and both agents stopped on "Operation not permitted". The
//!   baseline's metadata rule on the link alone turns a missing file into
//!   `ENOENT`, as the Linux mount view already answers, and leaves what
//!   exists there denied: contents, listing and attributes. The denials are
//!   checked against the host, which reads the same file. A missing name
//!   under a denied *directory* (`/Library`) already reads as missing, with
//!   no rule, which is why the link is all the fix needs.
//! - **ICU data stays out of the baseline** (D1, withdrawn). The same run
//!   found Claude Code needs `/usr/share/icu`; whoever needs it names it, an
//!   agent recipe as `system_data = ["icu"]`. The host reads the file and the
//!   session doesn't, so a baseline that starts granting it fails here.
//!
//! On Linux only the first claim applies, and only as "unchanged": the mount
//! view has no such file, and the render's metadata section is empty.
//!
//! Neutral surface (`test-runtime-fixture`): it needs a row with
//! `boundary_probes`, since telling `ENOENT` from `EPERM` takes a `cat`
//! that names the errno. See `tests/lifecycle_up.rs` for why it sets
//! `DEVCROFT_KEEPER_EXE` and lives in a file of its own.

mod common;

use common::{ProviderFixture, for_each_row};
use devcroft::lifecycle::{StatePaths, UpOptions, UpOutcome, down};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_devcroft");
const ENOENT: &str = "No such file or directory";
const EPERM: &str = "Operation not permitted";

fn run(fx: &dyn ProviderFixture, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .current_dir(fx.project_root())
        .output()
        .unwrap()
}

/// `script` under `bash -c` in the sandbox: whether it succeeded, and its
/// stdout and stderr together.
fn sh(fx: &dyn ProviderFixture, script: &str) -> (bool, String) {
    let out = run(fx, &["exec", fx.sandbox_name(), "--", "bash", "-c", script]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

/// A failed `script` whose message names `errno`, or a panic naming `what`.
fn refused(fx: &dyn ProviderFixture, what: &str, script: &str, errno: &str) {
    let (ok, text) = sh(fx, script);
    assert!(
        !ok && text.contains(errno),
        "row {}: {what}: expected a failure naming {errno:?}, got ok={ok}: {text}",
        fx.name()
    );
}

fn why(fx: &dyn ProviderFixture, path: &str, op: &str) -> String {
    let out = run(fx, &["why", "--path", path, "--op", op]);
    assert!(out.status.success(), "why {path} {op}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn system_paths_read_as_the_baseline_says() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }
    // SAFETY: set once, before any thread of this process reads it.
    unsafe {
        std::env::set_var("DEVCROFT_KEEPER_EXE", BIN);
    }
    for_each_row("sysbase", |fx| {
        if !fx.capabilities().boundary_probes {
            eprintln!(
                "skipping row {}: no `cat` or `bash` to tell ENOENT from EPERM",
                fx.name()
            );
            return;
        }
        let paths = StatePaths::new(fx.sandbox_name()).unwrap();
        let _ = std::fs::remove_dir_all(&paths.root);
        assert_eq!(
            fx.bring_up(&UpOptions::default())
                .unwrap_or_else(|e| panic!("row {}: up failed: {e}", fx.name())),
            UpOutcome::Started
        );

        // The control every refusal below depends on: bash and cat run, so a
        // failure is the file's, not a missing tool's.
        let (ok, text) = sh(fx, "cat < /dev/null && echo ready");
        assert!(ok && text.contains("ready"), "row {}: {text}", fx.name());

        let missing = format!("devcroft-missing-{}", std::process::id());
        for root in ["/etc", "/private/etc"] {
            if !std::path::Path::new(root).is_dir() {
                continue;
            }
            assert!(!std::path::Path::new(root).join(&missing).exists());
            refused(
                fx,
                "a missing file under /etc",
                &format!("cat {root}/{missing}/requirements.toml"),
                ENOENT,
            );
        }

        let render = run(fx, &["policy", "--render"]);
        assert!(render.status.success(), "{render:?}");
        let render = String::from_utf8_lossy(&render.stdout).into_owned();

        if cfg!(target_os = "macos") {
            // Contents and listings stay denied, though the host reads both.
            assert!(std::fs::read("/etc/hosts").is_ok());
            refused(fx, "reading /etc/hosts", "cat /etc/hosts", EPERM);
            refused(fx, "listing /etc", "ls /etc/", EPERM);
            refused(fx, "listing /private/etc", "ls /private/etc/", EPERM);
            refused(fx, "stat of /etc/hosts", "stat /etc/hosts", EPERM);
            assert!(why(fx, "/etc/hosts", "read").contains("DENIED"));
            // No rule needed under a denied directory: Seatbelt already
            // answers a missing name there as missing.
            assert!(std::path::Path::new("/Library").is_dir());
            refused(
                fx,
                "a missing file under /Library",
                &format!("cat /Library/{missing}/x"),
                ENOENT,
            );
            assert!(
                render.contains(&format!(
                    "filesystem.metadata:\n  {:<40} baseline\n",
                    "/etc"
                )),
                "{render}"
            );

            // ICU: not the baseline's, though the host reads it.
            let icu = "/usr/share/icu/icutzformat.txt";
            assert!(std::fs::read(icu).is_ok());
            refused(fx, "reading the ICU data", &format!("cat {icu}"), EPERM);
            assert!(why(fx, icu, "read").contains("DENIED"));
            assert!(!render.contains("/usr/share/icu"), "{render}");
        } else {
            assert!(
                render.contains("filesystem.metadata:\n  (none)"),
                "{render}"
            );
            assert!(!render.contains("/usr/share/icu"), "{render}");
        }

        down(fx.sandbox_name()).unwrap();
    });
}
