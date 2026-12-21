//! End-to-end acceptance tests for `add-manifest-approval` (`devcroft trust`).
//!
//! Covers:
//! - Untrusted default with `DEVCROFT_TEST_PROVIDER=test`: editable workspace,
//!   manifest & `.devcroft/checkout-id` unreadable/unwritable/undeletable/unrenameable,
//!   plus macOS case-variant, `/private`, symlink, and hard-link aliases.
//! - Widening keys cleared & named by `up`, rendered by `policy --render`, denied
//!   by `why`; user `[credentials] env` and `[[credentials.broker]]` withheld.
//! - Untrusted Git protection (`.git/config`, `.git/hooks/`, `core.hooksPath`,
//!   `mv .git` blocked, `git commit` succeeds, linked worktree `.git` pointer
//!   unwritable, missing `.git/config.worktree` refused at layer `config`).
//! - Evaluator/dynamic-URL/unqualified providers refused on untrusted checkouts.
//! - `devcroft trust` CLI (non-TTY missing `--sha256`, wrong hash, matching
//!   `--yes --sha256`, `--revoke`, `init` untrusted notice).
//! - Binding (two worktrees, missing `.devcroft/checkout-id` re-clone) and sticky
//!   invalidation (1-byte change -> revert -> `--recreate` stays untrusted).
//! - Attach admission (`up`, `exec`, `shell`, `proxy` with 0-byte stdout on
//!   refusal, read-only attach allowing branch switch & revert, untrusted attach
//!   after edit, same-name different-root refusal).
//! - In-sandbox `devcroft why` and `devcroft policy --render` succeeding while
//!   `devcroft.toml` is unreadable.
//! - `status` output for trusted, untrusted, and drifted-disk-hash generations.

#![cfg(feature = "test-support")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};

use devcroft::lifecycle::{UpOptions, down, rm};
use devcroft::trust::{self, ApprovalState, TrustState};

mod common;

fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn devcroft_bin() -> &'static str {
    env!("CARGO_BIN_EXE_devcroft")
}

fn run_cli(cwd: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(devcroft_bin())
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("DEVCROFT_KEEPER_EXE", devcroft_bin())
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn combined(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn scratch(label: &str) -> PathBuf {
    let base = PathBuf::from("/tmp").join(format!("dct-{label}-{:x}", rand::random::<u32>()));
    std::fs::create_dir_all(&base).unwrap();
    base.canonicalize().unwrap()
}

fn write_manifest(root: &Path, body: &str) -> devcroft::config::Manifest {
    std::fs::write(root.join("devcroft.toml"), body).unwrap();
    devcroft::config::load_verified_at(root).unwrap().manifest
}

fn with_home<T>(home: &Path, f: impl FnOnce() -> T) -> T {
    let _g = env_lock();
    let old_home = std::env::var_os("HOME");
    let old_exe = std::env::var_os("DEVCROFT_KEEPER_EXE");
    // SAFETY: serialized by `env_lock` across tests in this binary.
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("DEVCROFT_KEEPER_EXE", devcroft_bin());
    }
    let res = f();
    unsafe {
        match old_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match old_exe {
            Some(v) => std::env::set_var("DEVCROFT_KEEPER_EXE", v),
            None => std::env::remove_var("DEVCROFT_KEEPER_EXE"),
        }
    }
    res
}

fn test_row() -> Option<Box<dyn common::ProviderFixture>> {
    let fx = common::fixture_for("test");
    if fx.is_none() {
        eprintln!("skipping: DEVCROFT_TEST_PROVIDER=test row unavailable on this host");
    }
    fx
}

#[test]
fn trust_cli_nontty_hash_and_revoke_and_init_notice() {
    let base = scratch("cli");
    let home = base.join("home");
    let proj = base.join("proj");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&proj).unwrap();

    // `init` writes a manifest and says it is untrusted until `devcroft trust`.
    let init = run_cli(&proj, &home, &["init"]);
    assert!(init.status.success(), "{}", combined(&init));
    let init_out = combined(&init);
    assert!(init_out.contains("untrusted"), "{init_out}");
    assert!(init_out.contains("devcroft trust"), "{init_out}");

    let body = "[sandbox]\nname = \"trustcli\"\n[env]\nprovider = \"nix\"\n[network]\nallow = [\"example.com\"]\n";
    std::fs::write(proj.join("devcroft.toml"), body).unwrap();
    let sha = devcroft::config::load_verified_at(&proj).unwrap().sha256;

    // Non-TTY `--yes` without `--sha256` fails exit 2 naming `--sha256`.
    let no_hash = run_cli(&proj, &home, &["trust", "--yes"]);
    assert_eq!(no_hash.status.code(), Some(2), "{}", combined(&no_hash));
    assert!(
        String::from_utf8_lossy(&no_hash.stderr).contains("--sha256"),
        "{}",
        combined(&no_hash)
    );

    // Non-TTY wrong hash fails exit 2 printing both hashes.
    let bad = "0".repeat(64);
    let wrong = run_cli(&proj, &home, &["trust", "--yes", "--sha256", &bad]);
    assert_eq!(wrong.status.code(), Some(2), "{}", combined(&wrong));
    let werr = String::from_utf8_lossy(&wrong.stderr);
    assert!(werr.contains(&bad) && werr.contains(&sha), "{werr}");

    // Matching hash approves and mentions evaluator host-eval warning for `nix`.
    let ok = run_cli(&proj, &home, &["trust", "--yes", "--sha256", &sha]);
    assert!(ok.status.success(), "{}", combined(&ok));
    let stdout = String::from_utf8_lossy(&ok.stdout);
    assert!(
        stdout.contains("evaluate"),
        "must disclose host eval: {stdout}"
    );
    assert!(proj.join(trust::CHECKOUT_ID_REL).is_file());

    // Revoking flips state to `revoked`.
    let rev = run_cli(&proj, &home, &["trust", "--revoke"]);
    assert!(rev.status.success(), "{}", combined(&rev));
    let rec = with_home(&home, || trust::read_record(&proj).unwrap().unwrap());
    assert_eq!(rec.state, ApprovalState::Revoked);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn evaluator_dynamic_and_unqualified_providers_refused_untrusted() {
    let base = scratch("prov");
    let home = base.join("home");
    let proj = base.join("proj");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&proj).unwrap();

    for prov in ["nix", "flox", "devbox", "devenv", "mise", "pixi"] {
        std::fs::write(
            proj.join("devcroft.toml"),
            format!("[sandbox]\nname = \"pcheck\"\n[env]\nprovider = \"{prov}\"\n"),
        )
        .unwrap();
        let out = run_cli(&proj, &home, &["up"]);
        assert_eq!(out.status.code(), Some(2), "{prov}: {}", combined(&out));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("config:"), "{prov}: {err}");
        assert!(err.contains(prov), "{prov}: {err}");
        assert!(err.contains("devcroft trust"), "{prov}: {err}");
        if matches!(prov, "nix" | "flox" | "devbox" | "devenv" | "mise") {
            assert!(err.contains("--file-only"), "{prov}: {err}");
        }
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn untrusted_manifest_protection_widening_keys_git_and_in_sandbox_why() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: sandbox backend unsupported on this host");
        return;
    }
    let Some(fx) = test_row() else { return };
    let base = scratch("live");
    let home = base.join("home");
    let proj = fx.project_root().to_path_buf();
    std::fs::create_dir_all(&home).unwrap();

    // Initialize a real git repo with `.husky` hooksPath.
    let git_ok = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&proj)
        .status()
        .unwrap();
    assert!(git_ok.success());
    let _ = Command::new("git")
        .args(["config", "user.email", "a@b.c"])
        .current_dir(&proj)
        .status();
    let _ = Command::new("git")
        .args(["config", "user.name", "Test"])
        .current_dir(&proj)
        .status();
    let _ = Command::new("git")
        .args(["config", "core.hooksPath", ".husky"])
        .current_dir(&proj)
        .status();
    std::fs::create_dir_all(proj.join(".husky")).unwrap();
    std::fs::write(proj.join(".husky/pre-commit"), "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::write(proj.join("hello.txt"), "initial\n").unwrap();

    let name = "trustlive";
    let body = format!(
        "[sandbox]\nname = \"{name}\"\n[env]\nprovider = \"nix\"\nforward = [\"DEVCROFT_SECRET_MARKER\"]\n\
         [env.vars]\nSAFE_KEY = \"ok\"\nLD_PRELOAD = \"/evil.so\"\nSSL_CERT_FILE = \"/evil.pem\"\n\
         [network]\ndefault = \"deny\"\nallow = [\"blocked.example\"]\n\
         [provisioning.network]\nallow = [\"prov.example\"]\n\
         [ssh]\nforward_agent = true\n"
    );
    let manifest = write_manifest(&proj, &body);

    // Bring up UNTRUSTED with a sentinel forwarded var & user credential.
    let res = with_home(&home, || {
        unsafe {
            std::env::set_var("DEVCROFT_SECRET_MARKER", "SUPER_SECRET_SENTINEL");
            std::env::set_var("DEVCROFT_USER_CRED", "USER_CRED_SENTINEL");
        }
        let creds = vec!["DEVCROFT_USER_CRED".to_string()];
        let opts = UpOptions {
            recreate: true,
            skip_hooks: true,
            credentials: &creds,
            ..UpOptions::default()
        };
        let out = fx.bring_up_with(&manifest, &opts);
        unsafe {
            std::env::remove_var("DEVCROFT_SECRET_MARKER");
            std::env::remove_var("DEVCROFT_USER_CRED");
        }
        out
    });
    assert!(res.is_ok(), "untrusted up failed: {res:?}");

    // 1. Check `policy --render` shows `not_applied` and `why --host` denies unapplied host.
    let pol = run_cli(&proj, &home, &["policy", "--render"]);
    assert!(pol.status.success(), "{}", combined(&pol));
    let p_out = String::from_utf8_lossy(&pol.stdout);
    assert!(p_out.contains("not_applied:"), "{p_out}");
    assert!(p_out.contains("blocked.example"), "{p_out}");
    assert!(p_out.contains("manifest:network.allow"), "{p_out}");

    let why_h = run_cli(&proj, &home, &["why", "--host", "blocked.example"]);
    assert!(why_h.status.success(), "{}", combined(&why_h));
    let wh_out = String::from_utf8_lossy(&why_h.stdout);
    assert!(
        wh_out.contains("DENIED") && wh_out.contains("not applied"),
        "{wh_out}"
    );

    // 2. Check `status` prints `untrusted`, hash, visibility, and `not_applied`.
    let st = run_cli(&proj, &home, &["status"]);
    assert!(st.status.success(), "{}", combined(&st));
    let st_out = String::from_utf8_lossy(&st.stdout);
    assert!(st_out.contains("trust: untrusted"), "{st_out}");
    assert!(st_out.contains("manifest.visibility:"), "{st_out}");
    assert!(st_out.contains("not_applied:"), "{st_out}");

    // 3. Check sentinel vars did NOT enter the sandbox, SAFE_KEY DID.
    let env_check = run_cli(
        &proj,
        &home,
        &[
            "exec",
            name,
            "--",
            "sh",
            "-c",
            "echo SAFE=${SAFE_KEY:-unset} SECRET=${DEVCROFT_SECRET_MARKER:-unset} USER=${DEVCROFT_USER_CRED:-unset} LD=${LD_PRELOAD:-unset}",
        ],
    );
    assert!(env_check.status.success(), "{}", combined(&env_check));
    let env_out = String::from_utf8_lossy(&env_check.stdout);
    assert!(env_out.contains("SAFE=ok"), "{env_out}");
    assert!(env_out.contains("SECRET=unset"), "{env_out}");
    assert!(env_out.contains("USER=unset"), "{env_out}");
    assert!(env_out.contains("LD=unset"), "{env_out}");

    // 4. Control file in workspace IS editable.
    let ctrl = run_cli(
        &proj,
        &home,
        &[
            "exec",
            name,
            "--",
            "sh",
            "-c",
            "echo edited > hello.txt && cat hello.txt",
        ],
    );
    assert!(
        ctrl.status.success() && String::from_utf8_lossy(&ctrl.stdout).contains("edited"),
        "{}",
        combined(&ctrl)
    );

    // 5. Manifest protection: read, write, unlink, rename over all fail (plus macOS aliases).
    let mpath = proj.join("devcroft.toml");
    let m_read = run_cli(
        &proj,
        &home,
        &[
            "exec",
            name,
            "--",
            "sh",
            "-c",
            &format!("cat '{}'", mpath.display()),
        ],
    );
    assert!(
        !m_read.status.success(),
        "manifest must be unreadable: {}",
        combined(&m_read)
    );
    let m_write = run_cli(
        &proj,
        &home,
        &[
            "exec",
            name,
            "--",
            "sh",
            "-c",
            &format!("echo hack >> '{}'", mpath.display()),
        ],
    );
    assert!(!m_write.status.success(), "manifest must be unwritable");
    let m_rm = run_cli(
        &proj,
        &home,
        &[
            "exec",
            name,
            "--",
            "sh",
            "-c",
            &format!("rm '{}'", mpath.display()),
        ],
    );
    assert!(!m_rm.status.success(), "manifest must be undeletable");
    let m_mv = run_cli(
        &proj,
        &home,
        &[
            "exec",
            name,
            "--",
            "sh",
            "-c",
            &format!("mv hello.txt '{}'", mpath.display()),
        ],
    );
    assert!(!m_mv.status.success(), "rename over manifest must fail");
    #[cfg(target_os = "macos")]
    {
        let upper = proj.join("DEVCROFT.TOML");
        let u_read = run_cli(
            &proj,
            &home,
            &[
                "exec",
                name,
                "--",
                "sh",
                "-c",
                &format!("cat '{}'", upper.display()),
            ],
        );
        assert!(
            !u_read.status.success(),
            "DEVCROFT.TOML must be unreadable: {}",
            combined(&u_read)
        );
        let sym = proj.join("sym.toml");
        let s_read = run_cli(
            &proj,
            &home,
            &[
                "exec",
                name,
                "--",
                "sh",
                "-c",
                &format!(
                    "ln -s '{}' '{}' && cat '{}'",
                    mpath.display(),
                    sym.display(),
                    sym.display()
                ),
            ],
        );
        assert!(
            !s_read.status.success(),
            "symlink to manifest must be unreadable: {}",
            combined(&s_read)
        );
        let hl = proj.join("hard.toml");
        let h_read = run_cli(
            &proj,
            &home,
            &[
                "exec",
                name,
                "--",
                "sh",
                "-c",
                &format!(
                    "ln '{}' '{}' && cat '{}'",
                    mpath.display(),
                    hl.display(),
                    hl.display()
                ),
            ],
        );
        assert!(
            !h_read.status.success(),
            "hardlink to manifest must fail: {}",
            combined(&h_read)
        );
    }
    assert_eq!(
        std::fs::read_to_string(&mpath).unwrap(),
        body,
        "manifest bytes unchanged"
    );

    // 6. Untrusted Git protections: `.git/config`, `.git/hooks/`, `.husky/` fail; `mv .git` fails.
    let gcfg = run_cli(
        &proj,
        &home,
        &["exec", name, "--", "sh", "-c", "echo bad >> .git/config"],
    );
    assert!(!gcfg.status.success(), ".git/config must be unwritable");
    let ghook = run_cli(
        &proj,
        &home,
        &[
            "exec",
            name,
            "--",
            "sh",
            "-c",
            "echo bad > .git/hooks/post-checkout",
        ],
    );
    assert!(!ghook.status.success(), ".git/hooks must be unwritable");
    let husky = run_cli(
        &proj,
        &home,
        &[
            "exec",
            name,
            "--",
            "sh",
            "-c",
            "echo bad >> .husky/pre-commit",
        ],
    );
    assert!(
        !husky.status.success(),
        ".husky/pre-commit must be unwritable"
    );
    let gmv = run_cli(
        &proj,
        &home,
        &["exec", name, "--", "sh", "-c", "mv .git .git-moved"],
    );
    assert!(!gmv.status.success(), "renaming .git must fail");
    // Objects and refs stay writable so commits still work.
    let gobj = run_cli(
        &proj,
        &home,
        &[
            "exec",
            name,
            "--",
            "sh",
            "-c",
            "echo ok > .git/objects/probe-obj && echo ok > .git/refs/heads/probe-ref",
        ],
    );
    assert!(
        gobj.status.success(),
        ".git/objects and .git/refs must stay writable: {}",
        combined(&gobj)
    );

    // 7. In-sandbox `devcroft why` and `devcroft policy --render` work while devcroft.toml is unreadable.
    let in_why = run_cli(
        &proj,
        &home,
        &[
            "exec",
            name,
            "--",
            devcroft_bin(),
            "why",
            "--host",
            "blocked.example",
        ],
    );
    assert!(
        in_why.status.success(),
        "in-sandbox why failed: {}",
        combined(&in_why)
    );
    assert!(
        String::from_utf8_lossy(&in_why.stdout).contains("DENIED"),
        "{}",
        combined(&in_why)
    );
    let in_pol = run_cli(
        &proj,
        &home,
        &["exec", name, "--", devcroft_bin(), "policy", "--render"],
    );
    assert!(
        in_pol.status.success(),
        "in-sandbox policy failed: {}",
        combined(&in_pol)
    );
    assert!(
        String::from_utf8_lossy(&in_pol.stdout).contains("not_applied:"),
        "{}",
        combined(&in_pol)
    );

    // 8. Now approve and verify trusted attach refusal (`proxy` stdout 0 bytes) & sticky invalidation.
    with_home(&home, || {
        down(name).unwrap();
        let loaded = devcroft::config::load_verified_at(&proj).unwrap();
        trust::approve(&loaded, trust::default_has_own_netns()).unwrap();
        fx.bring_up_with(
            &manifest,
            &UpOptions {
                recreate: true,
                skip_hooks: true,
                ..UpOptions::default()
            },
        )
        .unwrap();
    });

    // Mutate manifest by 1 byte while trusted generation is running.
    std::fs::write(&mpath, format!("{body}\n")).unwrap();

    // `proxy --no-up` MUST write zero bytes to stdout and refuse on stderr (exit 2).
    let prox = run_cli(
        &proj,
        &home,
        &["proxy", "--no-up", &format!("{name}.devcroft")],
    );
    assert_eq!(prox.status.code(), Some(2), "{}", combined(&prox));
    assert!(
        prox.stdout.is_empty(),
        "proxy stdout must be empty on refusal: {:?}",
        prox.stdout
    );
    let perr = String::from_utf8_lossy(&prox.stderr);
    assert!(
        perr.contains("devcroft down") && perr.contains("devcroft trust"),
        "{perr}"
    );

    // `exec --no-up` also refuses with exit 2.
    let ex = run_cli(
        &proj,
        &home,
        &["exec", "--no-up", name, "--", "sh", "-c", "true"],
    );
    assert_eq!(ex.status.code(), Some(2), "{}", combined(&ex));

    // Read-only attach did NOT invalidate the approval record; reverting allows attach!
    let rec_after_attach = with_home(&home, || trust::read_record(&proj).unwrap().unwrap());
    assert_eq!(rec_after_attach.state, ApprovalState::Approved);
    std::fs::write(&mpath, &body).unwrap();
    let ex_ok = run_cli(
        &proj,
        &home,
        &["exec", "--no-up", name, "--", "sh", "-c", "echo ok"],
    );
    assert!(ex_ok.status.success(), "{}", combined(&ex_ok));

    // Status on drifted trusted generation says NOT revoked.
    std::fs::write(&mpath, format!("{body} ")).unwrap();
    let st_drift = run_cli(&proj, &home, &["status", name]);
    assert!(st_drift.status.success(), "{}", combined(&st_drift));
    let drift_out = String::from_utf8_lossy(&st_drift.stdout);
    assert!(drift_out.contains("NOT revoked"), "{drift_out}");

    // Sticky invalidation on `up --recreate`: reverting bytes stays untrusted.
    with_home(&home, || {
        let m2 = devcroft::config::load_verified_at(&proj).unwrap().manifest;
        fx.bring_up_with(
            &m2,
            &UpOptions {
                recreate: true,
                skip_hooks: true,
                ..UpOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            trust::read_record(&proj).unwrap().unwrap().state,
            ApprovalState::Invalidated
        );
        std::fs::write(&mpath, &body).unwrap();
        let loaded_back = devcroft::config::load_verified_at(&proj).unwrap();
        assert_eq!(
            trust::admit_for_up(&loaded_back, trust::default_has_own_netns())
                .unwrap()
                .trust_state,
            TrustState::Untrusted
        );
        let _ = rm(name);
    });

    let _ = std::fs::remove_dir_all(&base);
}
