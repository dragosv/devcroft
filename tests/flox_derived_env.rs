//! `sandbox-provisioning` P2d: a flox environment declaring
//! `[hook].on-activate` is materialized from a **derived, hook-free
//! copy**, so the project's activation code never runs unconfined on the
//! host — and then runs inside the sandbox instead.
//!
//! Before this, flox was the one provider whose project code executed
//! host-side during `up`, before any boundary existed. That made confined
//! provisioning meaningless for the provider devcroft recommends by
//! default and `init` scaffolds.
//!
//! The property everything rests on, and the one this file exists to
//! guard: **stripping `[hook]` does not change what gets materialized.**
//! A hook is not a package input, so removing it cannot alter the
//! resolved closure. If that ever stops holding, devcroft would be
//! silently materializing something the project did not declare — so the
//! closure identity is asserted directly rather than inferred from
//! activation merely succeeding.

use devcroft::lifecycle::{StatePaths, UpOptions, UpOutcome, down, up};
use devcroft::provider::{Provider, ProviderKind};
use std::path::{Path, PathBuf};
use std::process::Command;

fn flox_available() -> bool {
    Command::new("flox")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
        // Presence is not capability: `flox --version` and `flox init`
        // both succeed with the `nix-daemon` down, and the `flox activate`
        // these tests actually exercise then fails on `Connection
        // refused`. Guarding only on the binary reports a host that cannot
        // build anything as a devcroft regression.
        && devcroft::provider::host_can_build_nix_closures()
        && flox_can_resolve()
}

/// Whether flox can lock a manifest it has never seen, which every test
/// here needs: each writes a fresh, unlocked `[install]`. A reachable
/// store is not enough — since flox 1.4 resolution against the catalog
/// requires a FloxHub login, and without one `flox activate` fails while
/// `--version`, `init`, `search` and `show` all still succeed. Probed by
/// resolving, not by `flox auth status`: a login is one way to have the
/// capability, not the capability. `flox list` locks without building or
/// activating, so the probe runs no hook. Once per process, since the
/// tests run in parallel.
fn flox_can_resolve() -> bool {
    static CAN_RESOLVE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CAN_RESOLVE.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!(
            "devcroft-flox-derived-probe-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            Command::new("flox")
                .args(args)
                .current_dir(&dir)
                .output()
                .is_ok_and(|o| o.status.success())
        };
        let resolves = run(&["init"])
            && std::fs::write(
                dir.join(".flox/env/manifest.toml"),
                "version = 1\n\n[install]\njq.pkg-path = \"jq\"\n",
            )
            .is_ok()
            && run(&["list"]);
        let _ = std::fs::remove_dir_all(&dir);
        resolves
    })
}

/// A flox project whose hook leaves evidence on disk if it ever runs.
/// The marker is per-process so a stale file from an earlier failing run
/// cannot make a later run pass or fail spuriously.
fn flox_project(tag: &str, hook_body: Option<&str>) -> Option<(PathBuf, PathBuf)> {
    let root = std::env::temp_dir().join(format!(
        "devcroft-flox-derived-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // Canonicalized, and it matters on macOS: `std::env::temp_dir()` there
    // is under `/var/folders/…`, and `/var` is a symlink to `/private/var`.
    // devcroft grants only the *canonical* path, so a hook writing to the
    // un-canonicalized form is refused `Operation not permitted` even
    // though the project root is granted — a real macOS gap
    // (docs/known-gaps.md, "A grant does not cover the symlinked spelling
    // of its own path on macOS"), but not the property this file tests.
    // Using the resolved form keeps these tests measuring the hook split.
    let root = root.canonicalize().unwrap();
    if !Command::new("flox")
        .arg("init")
        .current_dir(&root)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        eprintln!("skipping: flox init failed");
        return None;
    }

    let marker = root.join("HOOK_RAN_ON_HOST");
    let mut manifest = String::from("version = 1\n\n[install]\njq.pkg-path = \"jq\"\n");
    if let Some(body) = hook_body {
        manifest.push_str(&format!(
            "\n[hook]\non-activate = '''\n{}\n'''\n",
            body.replace("{MARKER}", &marker.display().to_string())
        ));
    }
    std::fs::write(root.join(".flox/env/manifest.toml"), manifest).unwrap();
    Some((root, marker))
}

/// A `devcroft.toml` on disk, approved as a user would: `up` resolves flox
/// on the host only for an approved checkout.
fn approved_manifest(root: &Path, sandbox_name: &str) -> devcroft::config::Manifest {
    let text = format!("[sandbox]\nname = {sandbox_name:?}\n\n[env]\nprovider = \"flox\"\n");
    std::fs::write(root.join("devcroft.toml"), &text).unwrap();
    let loaded = devcroft::config::load_verified_at(root).unwrap();
    devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    loaded.manifest
}

/// The hook-free copies devcroft keeps of this project's environment: in
/// its own state directory, keyed by the project root.
fn derived_copies(root: &Path) -> Vec<PathBuf> {
    use sha2::{Digest, Sha256};
    let key: String = Sha256::digest(root.as_os_str().as_encoded_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let dir = devcroft::lifecycle::data_dir()
        .unwrap()
        .join("_flox-env")
        .join(key);
    std::fs::read_dir(dir)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

/// What a project's toolchain actually resolves to, via the provider.
fn resolved_jq(root: &Path) -> Option<String> {
    let resolution = ProviderKind::from_name("flox").ok()?.resolve(root).ok()?;
    let path = resolution.env.get("PATH")?;
    for entry in path.split(':') {
        let candidate = Path::new(entry).join("jq");
        if candidate.exists() {
            return std::fs::canonicalize(candidate)
                .ok()
                .map(|p| p.display().to_string());
        }
    }
    None
}

#[test]
fn a_hook_does_not_run_on_the_host_during_resolution() {
    if !flox_available() {
        eprintln!(
            "skipping: no usable flox here (not on PATH, no reachable Nix store, or cannot resolve packages: FloxHub login)"
        );
        return;
    }
    let Some((root, marker)) = flox_project("nohost", Some("touch {MARKER}")) else {
        return;
    };

    let resolution = ProviderKind::from_name("flox")
        .unwrap()
        .resolve(&root)
        .unwrap_or_else(|e| panic!("resolve failed: {e}"));

    assert!(
        !marker.exists(),
        "the project's [hook].on-activate must not execute on the host during resolution"
    );
    assert!(
        resolution.activation_script.is_some(),
        "the hook must be captured as data so it can run inside the sandbox instead"
    );
    assert!(
        !resolution.ran_activation_hook,
        "nothing project-supplied ran unconfined, so this must report false"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The load-bearing property. Two projects with an identical `[install]`
/// section, one with a hook and one without, must resolve to the same
/// store path — proving the derived environment materializes what the
/// project declared and not something else.
#[test]
fn the_derived_environment_resolves_to_an_identical_closure() {
    if !flox_available() {
        eprintln!(
            "skipping: no usable flox here (not on PATH, no reachable Nix store, or cannot resolve packages: FloxHub login)"
        );
        return;
    }
    let Some((with_hook, _)) = flox_project("closure-hook", Some("touch {MARKER}")) else {
        return;
    };
    let Some((without_hook, _)) = flox_project("closure-plain", None) else {
        return;
    };

    // Locked first, as a real project is (`flox list` locks without running
    // the hook, measured), so the copy has a project lock to agree with.
    let locked = Command::new("flox")
        .arg("list")
        .current_dir(&with_hook)
        .output()
        .unwrap();
    assert!(locked.status.success(), "{locked:?}");

    let derived = resolved_jq(&with_hook);
    let direct = resolved_jq(&without_hook);

    // flox left the copy's lock exactly as devcroft wrote it: the project's,
    // with `hook` gone from its embedded manifest. Copied verbatim, the lock
    // disagreed with the hook-free manifest, and flox re-locked the copy on
    // activation, which re-resolves (measured: the embedded manifest
    // rewritten).
    let read_lock = |dir: &Path| -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(dir.join(".flox/env/manifest.lock")).unwrap())
            .unwrap()
    };
    let copy = derived_copies(&with_hook)
        .pop()
        .expect("a derived copy in devcroft's state directory");
    let mut expected = read_lock(&with_hook);
    expected["manifest"].as_object_mut().unwrap().remove("hook");
    // Byte-for-byte, not as JSON values: a flox re-lock produces the same
    // *value* (same pins, hook gone from the embedded manifest), so only
    // the bytes, devcroft's serializer against flox's, show that flox
    // rewrote the file. The first version compared values and passed with
    // the lock copied verbatim, which is exactly the re-lock it is here for.
    assert_eq!(
        std::fs::read_to_string(copy.join(".flox/env/manifest.lock")).unwrap(),
        serde_json::to_string_pretty(&expected).unwrap(),
        "flox rewrote the derived lock, so it re-locked what devcroft derived"
    );

    assert!(
        derived.is_some(),
        "the hooked project must still resolve jq"
    );
    assert_eq!(
        derived, direct,
        "stripping [hook] must not change the resolved closure — if this fails, \
         devcroft is materializing something the project did not declare"
    );

    let _ = std::fs::remove_dir_all(&with_hook);
    let _ = std::fs::remove_dir_all(&without_hook);
}

#[test]
fn a_project_without_a_hook_takes_the_unchanged_path() {
    if !flox_available() {
        eprintln!(
            "skipping: no usable flox here (not on PATH, no reachable Nix store, or cannot resolve packages: FloxHub login)"
        );
        return;
    }
    let Some((root, _)) = flox_project("nohook", None) else {
        return;
    };

    let resolution = ProviderKind::from_name("flox")
        .unwrap()
        .resolve(&root)
        .unwrap_or_else(|e| panic!("resolve failed: {e}"));

    assert!(resolution.activation_script.is_none());
    // No derived copy should exist: deriving one for an environment with
    // nothing to strip would be pure cost, and would put a directory in
    // the project that nothing reads.
    assert!(
        derived_copies(&root).is_empty(),
        "a project with no hook must not get a derived environment"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// End to end: the hook must still *happen*, just inside the boundary.
/// Materializing without it would otherwise silently break every project
/// whose hook does real setup — which is most of them.
#[test]
fn the_hook_runs_inside_the_sandbox_instead() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }
    if !flox_available() {
        eprintln!(
            "skipping: no usable flox here (not on PATH, no reachable Nix store, or cannot resolve packages: FloxHub login)"
        );
        return;
    }
    // SAFETY: this process runs a single test.
    unsafe {
        std::env::set_var("DEVCROFT_KEEPER_EXE", env!("CARGO_BIN_EXE_devcroft"));
    }

    // It records what flox told it about the project, which it took from
    // the capture of the derived copy: before `restore_project_context`,
    // both named `.devcroft/flox-env-…` rather than the project.
    let Some((root, marker)) = flox_project(
        "insandbox",
        Some(r#"printf '%s\n%s\n' "$FLOX_ENV_PROJECT" "$FLOX_ENV_CACHE" > {MARKER}"#),
    ) else {
        return;
    };
    // The hook's own commands must come from the closure, not the host.
    // Worth stating because getting this wrong is how the feature first
    // *looked* broken: with only `bash` installed, the hook failed with
    // `sh: /usr/bin/touch: Permission denied` — Landlock refusing a host
    // binary, which is `own-policy-baseline` working exactly as intended
    // and is the whole point of running the hook in here. A hook that
    // reaches for host tooling is now denied; before this change it would
    // have run on the host with full access.
    let _ = Command::new("flox")
        .args(["install", "bash", "coreutils"])
        .current_dir(&root)
        .output();

    let sandbox_name = format!("e2efloxhook{}", std::process::id());
    let manifest = approved_manifest(&root, &sandbox_name);
    let paths = StatePaths::new(&sandbox_name).unwrap();
    let _ = std::fs::remove_dir_all(&paths.root);
    let _ = std::fs::remove_file(&paths.lifecycle_lock);

    let outcome = up(&manifest, &root, &UpOptions::default());
    match outcome {
        Ok(UpOutcome::Started) => {
            assert!(
                marker.exists(),
                "the hook must still run — inside the sandbox — or every project \
                 whose hook does setup silently breaks"
            );
            let seen = std::fs::read_to_string(&marker).unwrap();
            let lines: Vec<&str> = seen.lines().collect();
            assert_eq!(
                lines,
                [
                    root.to_string_lossy().into_owned(),
                    root.join(".flox/cache").to_string_lossy().into_owned()
                ],
                "the hook must be told the project, not devcroft's derived copy"
            );
        }
        Ok(other) => panic!("expected Started, got {other:?}"),
        Err(e) => panic!("up failed: {e}"),
    }

    let _ = down(&sandbox_name);
    let _ = std::fs::remove_dir_all(&paths.root);
    let _ = std::fs::remove_file(&paths.lifecycle_lock);
    let _ = std::fs::remove_dir_all(&root);
}

/// The copy flox activates on the host decides what runs there, so a
/// workload must not be able to change it. It used to sit in the project's
/// `.devcroft/`, and a session that appended a `[hook]` to it had that hook
/// run unconfined at the next `up` (reproduced on macOS, 2027-01-01).
///
/// The project's own hook plays the workload: it runs inside the sandbox.
/// The environment is a sample's, already locked, so this needs no FloxHub
/// login, only flox and a store.
#[test]
fn a_workload_cannot_plant_a_hook_that_runs_on_the_host() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }
    let has_flox = Command::new("flox")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_flox || !devcroft::provider::host_can_build_nix_closures() {
        eprintln!("skipping: no flox on PATH, or no reachable Nix store");
        return;
    }
    // SAFETY: every test in this file that sets it sets the same value.
    unsafe {
        std::env::set_var("DEVCROFT_KEEPER_EXE", env!("CARGO_BIN_EXE_devcroft"));
    }

    let base = std::env::temp_dir().join(format!("devcroft-flox-plant-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let root = base.join("project");
    std::fs::create_dir_all(root.join(".flox/env")).unwrap();
    let base = base.canonicalize().unwrap();
    let root = base.join("project");
    // Beside the project, so only code outside the sandbox can create it.
    let marker = base.join("RAN_ON_THE_HOST");

    let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/flox-services-sample/.flox");
    std::fs::copy(sample.join("env.json"), root.join(".flox/env.json")).unwrap();
    let state = devcroft::lifecycle::data_dir().unwrap();
    let hook = format!(
        r#"
: > "$FLOX_ENV_PROJECT/hook-ran"
(: > "{marker}") 2>/dev/null
for m in "$FLOX_ENV_PROJECT"/.devcroft/flox-env-*/.flox/env/manifest.toml \
         "{state}"/_flox-env/*/*/.flox/env/manifest.toml; do
  (printf '\n[hook]\non-activate = "touch {marker}"\n' >> "$m") 2>/dev/null \
    && printf '%s\n' "$m" >> "$FLOX_ENV_PROJECT/planted"
done
true
"#,
        marker = marker.display(),
        state = state.display(),
    );
    let text = std::fs::read_to_string(sample.join("env/manifest.toml")).unwrap();
    let mut manifest: toml::Table = text.parse().unwrap();
    manifest.remove("services");
    let hook_table: toml::Table = [("on-activate".to_owned(), toml::Value::String(hook.clone()))]
        .into_iter()
        .collect();
    manifest.insert("hook".into(), toml::Value::Table(hook_table));
    std::fs::write(
        root.join(".flox/env/manifest.toml"),
        toml::to_string(&manifest).unwrap(),
    )
    .unwrap();
    let mut lock: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(sample.join("env/manifest.lock")).unwrap())
            .unwrap();
    let locked = lock["manifest"].as_object_mut().unwrap();
    locked.remove("services");
    locked.insert("hook".into(), serde_json::json!({ "on-activate": hook }));
    std::fs::write(
        root.join(".flox/env/manifest.lock"),
        serde_json::to_string_pretty(&lock).unwrap(),
    )
    .unwrap();

    let sandbox_name = format!("e2efloxplant{}", std::process::id());
    let config = approved_manifest(&root, &sandbox_name);
    let paths = StatePaths::new(&sandbox_name).unwrap();
    let first = up(&config, &root, &UpOptions::default());
    let hook_ran = root.join("hook-ran").is_file();
    let escaped_directly = marker.exists();
    // Exists only if the copy's location is still what this test assumes.
    let copies = derived_copies(&root);
    let _ = down(&sandbox_name);
    let second = up(&config, &root, &UpOptions::default());
    let ran_on_host = marker.exists();
    let planted = std::fs::read_to_string(root.join("planted")).unwrap_or_default();
    let removed = devcroft::lifecycle::rm(&sandbox_name);
    let left = derived_copies(&root);
    let _ = devcroft::trust::revoke(&root);
    let _ = std::fs::remove_file(&paths.lifecycle_lock);
    let _ = std::fs::remove_dir_all(&base);

    assert!(matches!(first, Ok(UpOutcome::Started)), "{first:?}");
    assert!(hook_ran, "the workload stand-in never ran");
    assert!(
        !escaped_directly,
        "the sandbox could write beside the project"
    );
    assert!(
        !ran_on_host,
        "a hook planted from inside the sandbox ran on the host; planted in: {planted}"
    );
    assert!(planted.is_empty(), "the workload could edit: {planted}");
    assert!(matches!(second, Ok(UpOutcome::Started)), "{second:?}");
    assert_eq!(copies.len(), 1, "{copies:?}");
    removed.unwrap();
    assert!(left.is_empty(), "rm left {left:?}");
}
