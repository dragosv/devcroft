//! `validate-before-recreate`: startup checks that need only the manifest, the
//! user configuration and this shell run before anything is torn down,
//! resolved or created; a recreation that fails later says the sandbox is down
//! and keeps its recorded state; and `rm` does all of its per-sandbox work
//! inside the lifecycle critical section.
//!
//! Driven through the injection seam with a provider that counts how often it
//! is resolved and can be told to fail, so "the provider was not resolved" is
//! observed rather than inferred.

#![cfg(feature = "test-support")]

use devcroft::config::{BrokerDecl, parse};
use devcroft::lifecycle::{Health, StatePaths, UpError, UpOptions, UpOutcome, down, health, rm};
use devcroft::provider::{ProviderEntry, ProviderError, Resolution, ServiceSupport, Tier};
use devcroft::test_support::up_with_provider;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const MISSING: &str = "DCTEST_VBR_NEVER_SET";

fn store_path_with_bash() -> Option<PathBuf> {
    std::fs::read_dir("/nix/store")
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.join("bin/bash").is_file() && p.to_string_lossy().contains("bash"))
}

struct Row {
    store: PathBuf,
    resolved: AtomicUsize,
    fail: AtomicBool,
}

impl ProviderEntry for Row {
    fn resolve(&self, _: &Path) -> Result<Resolution, ProviderError> {
        self.resolved.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err(ProviderError::ResolutionFailed(
                "injected resolution failure".into(),
            ));
        }
        Ok(Resolution {
            env: BTreeMap::from([(
                "PATH".to_owned(),
                self.store.join("bin").display().to_string(),
            )]),
            unset: Vec::new(),
            read_only_grants: vec!["/nix/store".to_owned()],
            activation_script: None,
            services: ServiceSupport::Unsupported,
            ran_activation_hook: false,
        })
    }
    fn fingerprint(&self, _: &Path) -> Result<String, ProviderError> {
        Ok("validate-before-recreate-row".to_owned())
    }
    fn static_name(&self) -> &'static str {
        "nix"
    }
    fn tier(&self) -> Tier {
        Tier::Closure
    }
}

/// A fresh project and sandbox name, or `None` when this host can't run a
/// real sandbox (no backend, or no store bash for the keeper's shell).
fn setup(tag: &str) -> Option<(PathBuf, devcroft::config::Manifest, StatePaths, Row)> {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return None;
    }
    let Some(store) = store_path_with_bash() else {
        eprintln!("skipping: no /nix/store bash on this host");
        return None;
    };
    // SAFETY: the only variable this binary's tests set, to the same value.
    unsafe { std::env::set_var("DEVCROFT_KEEPER_EXE", env!("CARGO_BIN_EXE_devcroft")) };
    let pid = std::process::id();
    let project = PathBuf::from(format!("/tmp/dcvbr{tag}{pid}"));
    let _ = std::fs::remove_dir_all(&project);
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let name = format!("vbr{tag}{pid}");
    let text = format!("[sandbox]\nname = {name:?}\n");
    std::fs::write(project.join("devcroft.toml"), &text).unwrap();
    let loaded = devcroft::config::load_verified_at(&project).unwrap();
    devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    let (manifest, _) = parse(&text).unwrap();
    let paths = StatePaths::new(&name).unwrap();
    let _ = std::fs::remove_dir_all(&paths.root);
    let _ = std::fs::remove_file(&paths.lifecycle_lock);
    let row = Row {
        store,
        resolved: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
    };
    Some((project, manifest, paths, row))
}

fn healthy(paths: &StatePaths) -> bool {
    matches!(health(paths), Ok(Health::Healthy(_)))
}

fn cleanup(project: &Path, name: &str) {
    let _ = rm(name);
    let _ = std::fs::remove_dir_all(project);
    let _ = std::fs::remove_dir_all(xdg_dir(project));
}

fn broker(env: &str) -> BrokerDecl {
    BrokerDecl {
        host: "broker.invalid".into(),
        header: "x-api-key".into(),
        env: env.into(),
        endpoint_env: format!("{env}_ENDPOINT"),
        placeholder: None,
    }
}

fn xdg_dir(project: &Path) -> PathBuf {
    project.with_extension("xdg")
}

/// An `XDG_CONFIG_HOME` whose user configuration asks for `credential`.
fn user_config_requiring(project: &Path, credential: &str) -> PathBuf {
    let xdg = xdg_dir(project);
    std::fs::create_dir_all(xdg.join("devcroft")).unwrap();
    std::fs::write(
        xdg.join("devcroft/config.toml"),
        format!("[credentials]\nenv = [{credential:?}]\n"),
    )
    .unwrap();
    xdg
}

/// The built binary, run from `project`, with an empty user configuration
/// unless `xdg` names one.
fn devcroft_cmd(project: &Path, xdg: Option<&Path>) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_devcroft"));
    cmd.current_dir(project).env_remove(MISSING);
    match xdg {
        Some(dir) => cmd.env("XDG_CONFIG_HOME", dir),
        None => cmd.env("XDG_CONFIG_HOME", project.join(".no-user-config")),
    };
    cmd
}

#[test]
fn a_recreation_with_a_missing_credential_keeps_the_running_sandbox() {
    let Some((project, manifest, paths, row)) = setup("keep") else {
        return;
    };
    let name = manifest.sandbox.name.clone();
    let outcome = up_with_provider(&manifest, &project, &UpOptions::default(), &row);
    assert!(matches!(outcome, Ok(UpOutcome::Started)), "{outcome:?}");
    assert!(healthy(&paths));
    let resolved_once = row.resolved.load(Ordering::SeqCst);

    let missing = [MISSING.to_owned()];
    let recreate = UpOptions {
        recreate: true,
        credentials: &missing,
        ..UpOptions::default()
    };
    // A session started before the refused recreations.
    let mut session = devcroft_cmd(&project, None)
        .args(["exec", &name, "--", "sleep", "30"])
        .spawn()
        .unwrap();

    let outcome = up_with_provider(&manifest, &project, &recreate, &row);
    assert!(matches!(outcome, Err(UpError::Config(_))), "{outcome:?}");
    let brokers = [broker(MISSING)];
    let recreate_brokered = UpOptions {
        recreate: true,
        brokers: &brokers,
        ..UpOptions::default()
    };
    let outcome = up_with_provider(&manifest, &project, &recreate_brokered, &row);
    assert!(matches!(outcome, Err(UpError::Config(_))), "{outcome:?}");

    assert!(healthy(&paths), "the running keeper was stopped");
    assert_eq!(
        row.resolved.load(Ordering::SeqCst),
        resolved_once,
        "the provider ran"
    );
    let still_running = session.try_wait().unwrap().is_none();
    let _ = session.kill();
    let _ = session.wait();
    assert!(still_running, "the existing session ended");

    // Plain `up` on the healthy sandbox needs none of the startup checks.
    let plain = UpOptions {
        credentials: &missing,
        ..UpOptions::default()
    };
    let outcome = up_with_provider(&manifest, &project, &plain, &row);
    assert!(matches!(outcome, Ok(UpOutcome::AlreadyUp)), "{outcome:?}");

    // Neither does automatic startup: `exec` from a shell lacking the
    // credential the user configuration now asks for.
    let xdg = user_config_requiring(&project, MISSING);
    let status = devcroft_cmd(&project, Some(&xdg))
        .args(["exec", &name, "--", "true"])
        .status()
        .unwrap();
    assert!(status.success(), "exec on a healthy sandbox: {status:?}");

    let _ = down(&name);
    cleanup(&project, &name);
}

#[test]
fn a_failed_preflight_on_a_new_sandbox_resolves_nothing_and_creates_no_state() {
    let Some((project, manifest, paths, row)) = setup("new") else {
        return;
    };
    let name = manifest.sandbox.name.clone();
    let missing = [MISSING.to_owned()];
    let opts = UpOptions {
        credentials: &missing,
        ..UpOptions::default()
    };
    let outcome = up_with_provider(&manifest, &project, &opts, &row);
    assert!(matches!(outcome, Err(UpError::Config(_))), "{outcome:?}");
    assert_eq!(row.resolved.load(Ordering::SeqCst), 0, "the provider ran");
    assert!(!paths.root.exists(), "state was created");

    // Automatic startup reports the same layer and exit code as `up`.
    let xdg = user_config_requiring(&project, MISSING);
    let out = devcroft_cmd(&project, Some(&xdg))
        .args(["exec", &name, "--", "true"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("config:") && stderr.contains(MISSING),
        "{stderr}"
    );
    assert!(!paths.root.exists(), "state was created");
    cleanup(&project, &name);
}

#[test]
fn a_recreation_that_fails_after_teardown_keeps_the_recorded_state() {
    let Some((project, manifest, paths, row)) = setup("late") else {
        return;
    };
    let name = manifest.sandbox.name.clone();
    let outcome = up_with_provider(&manifest, &project, &UpOptions::default(), &row);
    assert!(matches!(outcome, Ok(UpOutcome::Started)), "{outcome:?}");

    row.fail.store(true, Ordering::SeqCst);
    let recreate = UpOptions {
        recreate: true,
        ..UpOptions::default()
    };
    let outcome = up_with_provider(&manifest, &project, &recreate, &row);
    assert!(matches!(outcome, Err(UpError::Provider(_))), "{outcome:?}");
    assert!(
        !healthy(&paths),
        "a recreation that failed after teardown left it up"
    );
    assert!(
        paths.meta.exists(),
        "the previous state is no longer recorded"
    );

    // After the cause is fixed, plain `up` brings it back.
    row.fail.store(false, Ordering::SeqCst);
    let outcome = up_with_provider(&manifest, &project, &UpOptions::default(), &row);
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(healthy(&paths));

    let _ = down(&name);
    cleanup(&project, &name);
}

#[test]
fn rm_racing_up_never_leaves_recorded_state_without_its_artifacts() {
    let Some((project, manifest, paths, row)) = setup("race") else {
        return;
    };
    let name = manifest.sandbox.name.clone();
    let artifacts = devcroft::services::artifact_dir(&project, &name);
    for round in 0..3 {
        let outcome = up_with_provider(&manifest, &project, &UpOptions::default(), &row);
        assert!(outcome.is_ok(), "round {round}: {outcome:?}");
        std::thread::scope(|s| {
            s.spawn(|| {
                let _ = rm(&name);
            });
            s.spawn(|| {
                let _ = up_with_provider(&manifest, &project, &UpOptions::default(), &row);
            });
        });
        assert_eq!(
            paths.meta.exists(),
            artifacts.join("home").exists(),
            "round {round}: `Meta` and the sandbox's artifacts disagree"
        );
        let _ = rm(&name);
    }
    cleanup(&project, &name);
}
