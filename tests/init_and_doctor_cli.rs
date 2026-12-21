//! `devcroft init` and `devcroft doctor` (cli spec's "init"/"doctor"
//! requirements, task 7.1), through the real built binary. `init` needs
//! no external tooling at all (it only touches the filesystem).
//!
//! `doctor` probes the kernel for Landlock support and shells out to
//! whichever provider the discovered manifest declares — so a test gates
//! only on what its own assertions need, never on the full set. A test
//! asserting about nix does not gate on flox, and vice versa: that
//! asymmetry is the behaviour two of these tests exist to pin down.

use std::path::PathBuf;
use std::process::Command;

fn scratch_project(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devcroft-init-doctor-cli-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(cwd: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap()
}

/// These tests are about the backend/provider/manifest lines specifically,
/// not about every independent check `doctor` runs. Asserting blanket
/// `doctor` success would make them depend on optional host capabilities
/// they have nothing to do with, so this only fails on a `[FAIL]` line the
/// test doesn't already expect.
///
/// The tolerated set used to include `gvisor-backend`, for a tier whose
/// probe could legitimately fail on a host with an unusable `runsc`
/// platform. `remove-gvisor-backend` deleted the tier and the check, so
/// that entry went with it — a tolerance for a `[FAIL]` line no code can
/// emit is not harmless: it is a filter that would silently swallow a real
/// failure if the name were ever reused.
fn assert_no_unexpected_doctor_failures(stdout: &str) {
    // `provider: nix` is tolerated because it is an optional capability
    // whose absence says nothing about the backend/provider/manifest
    // lines these tests are actually about. It earns its place only now
    // that `doctor`
    // probes flakes with a real evaluation — it used to probe with `nix
    // flake --help`, which succeeds even when the experimental feature
    // is off, so this line could never fire and the tests passed on a
    // host where `up` would have failed.
    let unexpected: Vec<&str> = stdout
        .lines()
        .filter(|l| {
            l.starts_with("[FAIL]")
                && !l.starts_with("[FAIL] provider: nix")
                // Same reasoning as nix: devbox's own probe depends on
                // Nix being usable too, an independent capability these
                // tests aren't about.
                && !l.starts_with("[FAIL] provider: devbox")
                // And devenv, which is a frontend over Nix for the same
                // reason devbox is.
                && !l.starts_with("[FAIL] provider: devenv")
                // And the substrate under both: a host whose nix-daemon is
                // not running fails this legitimately, and these tests are
                // about `init`/`doctor`'s own reporting rather than about
                // whether this particular machine can build anything.
                && !l.starts_with("[FAIL] nix store:")
        })
        .collect();
    assert!(
        unexpected.is_empty(),
        "unexpected doctor failures: {unexpected:?}\nfull output: {stdout}"
    );
}

#[test]
fn init_generates_a_manifest_that_parses_with_no_warnings() {
    let dir = scratch_project("basic");

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let manifest_path = dir.join("devcroft.toml");
    assert!(manifest_path.exists());

    let text = std::fs::read_to_string(&manifest_path).unwrap();
    let (manifest, warnings) = devcroft::config::parse(&text).unwrap();
    assert!(
        warnings.is_empty(),
        "a freshly generated manifest should never itself trigger a warning, got {warnings:?}"
    );
    assert_eq!(manifest.env.provider, "flox");
    assert!(!manifest.sandbox.name.is_empty());

    assert!(
        String::from_utf8_lossy(&out.stdout).contains("run `flox init` before `devcroft up`"),
        "no .flox/ present should point at `flox init`"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_slugifies_the_directory_name() {
    let parent = scratch_project("slug");
    let dir = parent.join("My_Weird Project Name!!");
    std::fs::create_dir_all(&dir).unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert!(
        devcroft::config::is_valid_name(&manifest.sandbox.name),
        "generated name {:?} must itself be a valid sandbox name",
        manifest.sandbox.name
    );

    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn init_refuses_to_overwrite_without_force() {
    let dir = scratch_project("noforce");

    assert!(run(&dir, &["init"]).status.success());
    let first = std::fs::read_to_string(dir.join("devcroft.toml")).unwrap();

    let out = run(&dir, &["init"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--force"),
        "the error should mention --force"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("devcroft.toml")).unwrap(),
        first,
        "a rejected init must not touch the existing manifest"
    );

    let out = run(&dir, &["init", "--force"]);
    assert!(out.status.success());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_detects_an_existing_flox_environment() {
    let dir = scratch_project("flox");
    std::fs::create_dir_all(dir.join(".flox")).unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("ready for `devcroft up`"),
        "an existing .flox/ should skip the flox-init advice"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_advises_on_a_pinned_rust_toolchain_without_flox() {
    let dir = scratch_project("rust-pin");
    std::fs::write(
        dir.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"stable\"\n",
    )
    .unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("rust-toolchain.toml"));
    assert!(stdout.contains("rustup alone"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_advises_on_a_pinned_node_version_without_flox() {
    let dir = scratch_project("nvmrc");
    std::fs::write(dir.join(".nvmrc"), "20\n").unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(".nvmrc"));
    assert!(stdout.contains("nvm alone"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_advises_on_a_pinned_python_version_without_flox() {
    let dir = scratch_project("pyversion");
    std::fs::write(dir.join(".python-version"), "3.12\n").unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(".python-version"));
    assert!(stdout.contains("pyenv alone"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_prefers_an_existing_flox_environment_over_a_toolchain_pin() {
    let dir = scratch_project("flox-over-pin");
    std::fs::create_dir_all(dir.join(".flox")).unwrap();
    std::fs::write(
        dir.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"stable\"\n",
    )
    .unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("ready for `devcroft up`"),
        "an existing .flox/ should win over a toolchain pin, got {stdout:?}"
    );
    assert!(
        !stdout.contains("rustup alone"),
        "pin advice should not print when .flox/ already exists, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_detects_an_existing_nix_flake() {
    let dir = scratch_project("flake");
    std::fs::write(
        dir.join("flake.nix"),
        "{ description = \"x\"; outputs = { self }: {}; }",
    )
    .unwrap();
    std::fs::write(dir.join("flake.lock"), "{}").unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(manifest.env.provider, "nix");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("ready for `devcroft up`"),
        "a flake with flake.lock should be ready, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_on_a_flake_without_lock_advises_locking_it() {
    let dir = scratch_project("flake-nolock");
    std::fs::write(
        dir.join("flake.nix"),
        "{ description = \"x\"; outputs = { self }: {}; }",
    )
    .unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(manifest.env.provider, "nix");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("nix flake lock"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_prefers_flox_over_a_flake_when_both_are_present() {
    let dir = scratch_project("flox-and-flake");
    std::fs::create_dir_all(dir.join(".flox")).unwrap();
    std::fs::write(
        dir.join("flake.nix"),
        "{ description = \"x\"; outputs = { self }: {}; }",
    )
    .unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(
        manifest.env.provider, "flox",
        "flox must win when both a flox environment and a flake are present"
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ready for `devcroft up`"));
    assert!(
        stdout.contains("flake.nix") && stdout.contains("provider = \"nix\""),
        "should note the flake was also found and is available, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_prefers_an_existing_flake_over_a_toolchain_pin() {
    let dir = scratch_project("flake-over-pin");
    std::fs::write(
        dir.join("flake.nix"),
        "{ description = \"x\"; outputs = { self }: {}; }",
    )
    .unwrap();
    std::fs::write(dir.join("flake.lock"), "{}").unwrap();
    std::fs::write(
        dir.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"stable\"\n",
    )
    .unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("rustup alone"),
        "pin advice should not print when flake.nix already exists, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// cli spec: "Init on a devenv project".
#[test]
fn init_detects_an_existing_devenv_project() {
    let dir = scratch_project("devenv");
    std::fs::write(dir.join("devenv.nix"), "{ pkgs, ... }: { }\n").unwrap();
    std::fs::write(dir.join("devenv.lock"), r#"{"nodes": {}}"#).unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(manifest.env.provider, "devenv");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("ready for `devcroft up`"),
        "a locked devenv project should be ready, got {stdout:?}"
    );
    assert!(
        !stdout.contains("devenv update"),
        "should not advise locking when devenv.lock exists, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The lock command is `devenv update`, measured against devenv 2.2.2
/// rather than inferred from the name (add-devenv-provider task 0.7) —
/// the spec states the property, and this asserts the command that
/// satisfies it on the version devcroft was built against.
#[test]
fn init_on_an_unlocked_devenv_project_advises_the_lock_command() {
    let dir = scratch_project("devenv-unlocked");
    std::fs::write(dir.join("devenv.nix"), "{ pkgs, ... }: { }\n").unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("devenv update"),
        "an unlocked devenv project must name the command that writes the lockfile, \
         got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// cli spec: "devenv and a flake both present". The order is a
/// deterministic tiebreak and the alternative is named, so a user who
/// wanted the flake can see it — devenv writes no root `flake.nix` of its
/// own (measured for 2.2.2), so one beside a `devenv.nix` was authored
/// deliberately.
#[test]
fn init_prefers_devenv_over_a_bare_flake_and_names_the_alternative() {
    let dir = scratch_project("devenv-and-flake");
    std::fs::write(dir.join("devenv.nix"), "{ pkgs, ... }: { }\n").unwrap();
    std::fs::write(dir.join("devenv.lock"), r#"{"nodes": {}}"#).unwrap();
    std::fs::write(dir.join("flake.nix"), "{ outputs = _: { }; }\n").unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(manifest.env.provider, "devenv");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("flake.nix") && stdout.contains("provider = \"nix\""),
        "the flake that lost the tiebreak must still be named, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// devbox outranks devenv, and the loser is still named. Asserts the
/// documented order rather than only its first and last entries.
#[test]
fn init_prefers_devbox_over_devenv_and_names_the_alternative() {
    let dir = scratch_project("devbox-and-devenv");
    std::fs::write(dir.join("devbox.json"), "{}").unwrap();
    std::fs::write(dir.join("devbox.lock"), r#"{"packages": {}}"#).unwrap();
    std::fs::write(dir.join("devenv.nix"), "{ pkgs, ... }: { }\n").unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(manifest.env.provider, "devbox");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("devenv.nix") && stdout.contains("provider = \"devenv\""),
        "the devenv project that lost the tiebreak must still be named, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// cli spec: "An existing environment supersedes any toolchain pin" —
/// asserted for devenv, the entry the requirement gained here.
#[test]
fn init_on_a_devenv_project_does_not_print_toolchain_pin_advice() {
    let dir = scratch_project("devenv-and-rust-pin");
    std::fs::write(dir.join("devenv.nix"), "{ pkgs, ... }: { }\n").unwrap();
    std::fs::write(dir.join("devenv.lock"), r#"{"nodes": {}}"#).unwrap();
    std::fs::write(
        dir.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"stable\"\n",
    )
    .unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("rust-toolchain.toml"),
        "an existing environment supersedes pin advice, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_detects_an_existing_devbox_project() {
    let dir = scratch_project("devbox");
    std::fs::write(
        dir.join("devbox.json"),
        r#"{"packages": ["ripgrep@latest"]}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("devbox.lock"),
        r#"{"packages": {"ripgrep@latest": {}}}"#,
    )
    .unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(manifest.env.provider, "devbox");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("ready for `devcroft up`"),
        "a devbox project with everything locked should be ready, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_on_a_devbox_project_with_unresolved_packages_advises_install() {
    let dir = scratch_project("devbox-unresolved");
    std::fs::write(
        dir.join("devbox.json"),
        r#"{"packages": ["ripgrep@latest"]}"#,
    )
    .unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(manifest.env.provider, "devbox");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("devbox install"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// Spec: "Init on a devbox project declaring no packages".
///
/// **Corrected by adversarial review**, along with the `env-provider`
/// scenario it mirrored: a zero-package devbox project is *not* ready for
/// `up` without a lockfile, because devbox's stdenv comes from a base
/// nixpkgs entry that stays floating until `devbox install` pins it.
#[test]
fn init_on_a_devbox_project_declaring_no_packages_still_advises_install() {
    let dir = scratch_project("devbox-empty");
    std::fs::write(dir.join("devbox.json"), "{}").unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("devbox install"),
        "a zero-package devbox project still has its base nixpkgs to lock, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The other side of that correction: once a lockfile exists, `init` says
/// ready — so the advice above is not simply unconditional.
#[test]
fn init_on_a_fully_locked_devbox_project_is_ready() {
    let dir = scratch_project("devbox-locked");
    std::fs::write(dir.join("devbox.json"), "{}").unwrap();
    std::fs::write(dir.join("devbox.lock"), r#"{"packages": {}}"#).unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("ready for `devcroft up`"),
        "a locked devbox project should be ready, got {stdout:?}"
    );
    assert!(
        !stdout.contains("devbox install"),
        "should not advise locking when a lockfile exists, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_prefers_flox_over_devbox_when_both_are_present() {
    let dir = scratch_project("flox-and-devbox");
    std::fs::create_dir_all(dir.join(".flox")).unwrap();
    std::fs::write(dir.join("devbox.json"), r#"{"packages": []}"#).unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(
        manifest.env.provider, "flox",
        "flox must win when both a flox environment and a devbox project are present"
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("devbox.json") && stdout.contains("provider = \"devbox\""),
        "should note the devbox project was also found and is available, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_prefers_devbox_over_a_flake_when_both_are_present() {
    let dir = scratch_project("devbox-and-flake");
    std::fs::write(dir.join("devbox.json"), r#"{"packages": []}"#).unwrap();
    std::fs::write(
        dir.join("flake.nix"),
        "{ description = \"x\"; outputs = { self }: {}; }",
    )
    .unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(
        manifest.env.provider, "devbox",
        "devbox must win when both a devbox project and a bare flake are present"
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("flake.nix") && stdout.contains("provider = \"nix\""),
        "should note the flake was also found and is available, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_prefers_an_existing_devbox_project_over_a_toolchain_pin() {
    let dir = scratch_project("devbox-over-pin");
    std::fs::write(dir.join("devbox.json"), r#"{"packages": []}"#).unwrap();
    std::fs::write(
        dir.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"stable\"\n",
    )
    .unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("rustup alone"),
        "pin advice should not print when devbox.json already exists, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_disambiguates_a_real_name_collision_across_projects() {
    if Command::new("flox").arg("--version").output().is_err()
        || !devcroft::provider::host_can_build_nix_closures()
    {
        eprintln!("skipping: no usable flox here (not on PATH, or no reachable Nix store)");
        return;
    }
    unsafe {
        std::env::set_var("DEVCROFT_KEEPER_EXE", env!("CARGO_BIN_EXE_devcroft"));
    }

    // Two unrelated projects that happen to share a leaf directory name —
    // ~/proiect-A/api and ~/proiect-B/api from the report this test is
    // covering — so both would default to the same plain slug "api".
    let parent = scratch_project("collision");
    let project_a = parent.join("proiect-A").join("api");
    let project_b = parent.join("proiect-B").join("api");
    std::fs::create_dir_all(&project_a).unwrap();
    std::fs::create_dir_all(&project_b).unwrap();
    for p in [&project_a, &project_b] {
        assert!(
            Command::new("flox")
                .arg("init")
                .current_dir(p)
                .output()
                .unwrap()
                .status
                .success()
        );
    }

    // First project: no prior state under "api" anywhere, so it gets the
    // plain slug, and `up` actually starts it (real state, real meta).
    assert!(run(&project_a, &["init"]).status.success());
    let (manifest_a, _) =
        devcroft::config::parse(&std::fs::read_to_string(project_a.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(manifest_a.sandbox.name, "api");
    let sha_a = devcroft::config::load_verified_at(&project_a)
        .unwrap()
        .sha256;
    let trust_a = run(&project_a, &["trust", "--yes", "--sha256", &sha_a]);
    assert!(trust_a.status.success(), "{trust_a:?}");
    let up_a = run(&project_a, &["up"]);
    assert!(up_a.status.success(), "{up_a:?}");

    // Second project: state for "api" now exists and belongs to project_a,
    // not project_b — a real collision, so init must disambiguate.
    let out_b = run(&project_b, &["init"]);
    assert!(out_b.status.success(), "{out_b:?}");
    let (manifest_b, _) =
        devcroft::config::parse(&std::fs::read_to_string(project_b.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_ne!(
        manifest_b.sandbox.name, "api",
        "a real collision must not silently reuse the colliding name"
    );
    assert!(
        manifest_b.sandbox.name.starts_with("api-"),
        "got {:?}",
        manifest_b.sandbox.name
    );
    assert!(devcroft::config::is_valid_name(&manifest_b.sandbox.name));

    // Re-running init in project_a itself (same project, not a collision)
    // must still keep the plain slug.
    assert!(run(&project_a, &["init", "--force"]).status.success());
    let (manifest_a2, _) =
        devcroft::config::parse(&std::fs::read_to_string(project_a.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(manifest_a2.sandbox.name, "api");

    let _ = run(&project_a, &["rm", "--yes"]);
    let _ = std::fs::remove_dir_all(
        devcroft::lifecycle::StatePaths::new(&manifest_a.sandbox.name)
            .unwrap()
            .root,
    );
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn doctor_reports_backend_and_provider_when_installed() {
    // `nono` is no longer a runtime dependency of the backend check at all
    // (use-nono-library: it's a linked crate, not a `PATH` lookup). What
    // gates skipping is whether the kernel actually has Landlock — this
    // test asserts doctor prints `[PASS] backend:`, which it correctly
    // will not do on a host where the probe fails.
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }
    if Command::new("flox").arg("--version").output().is_err()
        || !devcroft::provider::host_can_build_nix_closures()
    {
        eprintln!("skipping: no usable flox here (not on PATH, or no reachable Nix store)");
        return;
    }

    let dir = scratch_project("doctor");
    let out = run(&dir, &["doctor"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_no_unexpected_doctor_failures(&stdout);
    assert!(stdout.contains("[PASS] backend:"));
    assert!(stdout.contains("[PASS] provider: flox"));
    assert!(
        stdout.contains("no devcroft.toml found from here"),
        "an empty scratch dir has no manifest to check degradation for"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `doctor` checks the provider the project declares, and no others.
///
/// The regression: it used to probe `flox` unconditionally and `[FAIL]`
/// when absent, so a project with `provider = "nix"` was told its
/// environment was broken on a host that deliberately has no flox — and
/// because the checks were chained with `&&`, the nix probe that project
/// actually depends on never ran at all. Deliberately does **not** gate
/// on flox being installed: the whole point is that this project does
/// not need it.
#[test]
fn doctor_checks_only_the_provider_the_manifest_declares() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }

    let dir = scratch_project("doctor-nix-only");
    std::fs::write(
        dir.join("devcroft.toml"),
        "[sandbox]\nname = \"doctornixonly\"\n[env]\nprovider = \"nix\"\n",
    )
    .unwrap();

    let stdout = String::from_utf8_lossy(&run(&dir, &["doctor"]).stdout).into_owned();

    assert!(
        !stdout.contains("provider: flox"),
        "a nix project must not report on flox at all, got:\n{stdout}"
    );
    assert!(
        stdout.contains("provider: nix"),
        "a nix project must report on nix, got:\n{stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The converse, and the case that must keep working: a flox project
/// reports flox and stays silent about nix.
#[test]
fn doctor_on_a_flox_project_does_not_report_nix() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }

    let dir = scratch_project("doctor-flox-only");
    std::fs::write(
        dir.join("devcroft.toml"),
        "[sandbox]\nname = \"doctorfloxonly\"\n[env]\nprovider = \"flox\"\n",
    )
    .unwrap();

    let stdout = String::from_utf8_lossy(&run(&dir, &["doctor"]).stdout).into_owned();

    assert!(
        !stdout.contains("provider: nix"),
        "a flox project must not report on nix at all, got:\n{stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Task 4.2: a devbox project reports devbox and stays silent about flox
/// and nix — the same per-provider scoping the nix/flox pair above
/// already pins, now exercised for the third provider.
#[test]
fn doctor_on_a_devbox_project_reports_devbox_and_stays_silent_about_flox_and_nix() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }

    let dir = scratch_project("doctor-devbox-only");
    std::fs::write(
        dir.join("devcroft.toml"),
        "[sandbox]\nname = \"doctordevboxonly\"\n[env]\nprovider = \"devbox\"\n",
    )
    .unwrap();

    let stdout = String::from_utf8_lossy(&run(&dir, &["doctor"]).stdout).into_owned();

    assert!(
        !stdout.contains("provider: flox"),
        "a devbox project must not report on flox at all, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("provider: nix"),
        "a devbox project must not report on the nix *provider* line — devbox's own \
         Nix-usability probe reports under \"provider: devbox\", not \"provider: nix\", \
         got:\n{stdout}"
    );
    assert!(
        stdout.contains("provider: devbox"),
        "a devbox project must report on devbox, got:\n{stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// cli spec: "Only the declared provider is required", for devenv. The
/// Nix line matters here for the same reason it does under devbox:
/// devenv's own Nix-usability probe reports under "provider: devenv", so
/// a separate "provider: nix" line would mean doctor is reporting on a
/// provider this project does not declare.
#[test]
fn doctor_on_a_devenv_project_reports_devenv_and_stays_silent_about_the_others() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }

    let dir = scratch_project("doctor-devenv-only");
    std::fs::write(
        dir.join("devcroft.toml"),
        "[sandbox]\nname = \"doctordevenvonly\"\n[env]\nprovider = \"devenv\"\n",
    )
    .unwrap();

    let stdout = String::from_utf8_lossy(&run(&dir, &["doctor"]).stdout).into_owned();

    assert!(
        !stdout.contains("provider: flox"),
        "a devenv project must not report on flox at all, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("provider: devbox"),
        "a devenv project must not report on devbox at all, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("provider: nix"),
        "a devenv project must not report on the nix *provider* line — devenv's own \
         Nix-usability probe reports under \"provider: devenv\", got:\n{stdout}"
    );
    assert!(
        stdout.contains("provider: devenv"),
        "a devenv project must report on devenv, got:\n{stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// cli spec: "devenv present but Nix is not" — the failure names Nix as
/// **devenv's own** unmet requirement rather than suggesting a different
/// provider. Only assertable where devenv is installed and Nix is not, so
/// it self-skips on every other host; what it must never do is pass by
/// asserting nothing on a host where devenv is present and Nix works.
#[test]
fn doctor_reports_nix_as_devenvs_own_requirement() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }
    let devenv_present = std::process::Command::new("devenv")
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !devenv_present {
        eprintln!("skipping: devenv is not installed on this host");
        return;
    }

    let dir = scratch_project("doctor-devenv-nix");
    std::fs::write(
        dir.join("devcroft.toml"),
        "[sandbox]\nname = \"doctordevenvnix\"\n[env]\nprovider = \"devenv\"\n",
    )
    .unwrap();

    let stdout = String::from_utf8_lossy(&run(&dir, &["doctor"]).stdout).into_owned();
    let line = stdout
        .lines()
        .find(|l| l.contains("provider: devenv"))
        .unwrap_or_else(|| panic!("no devenv provider line in:\n{stdout}"))
        .to_string();

    let nix_usable = std::process::Command::new("nix")
        .arg("eval")
        .arg("--expr")
        .arg("1")
        .output()
        .is_ok_and(|o| o.status.success());
    if nix_usable {
        assert!(
            line.starts_with("[PASS]") && line.contains("nix usable"),
            "devenv and a usable nix should pass, got: {line}"
        );
    } else {
        assert!(
            line.starts_with("[FAIL]") && line.contains("Nix is not usable"),
            "an unusable Nix must be reported as devenv's own unmet requirement, got: {line}"
        );
        assert!(
            !line.contains("provider = \"nix\"") && !line.contains("use flox"),
            "the message must not suggest switching providers, got: {line}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn doctor_reports_nix_when_installed_with_flakes_enabled() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }
    // No flox gate: this test asserts about nix, and `doctor` in a
    // directory with no manifest requires no provider at all.
    // Must match `doctor`'s own probe exactly, or this test skips on a
    // different condition than the one it asserts about. `nix flake
    // --help` — what this used to use — succeeds even with the
    // experimental feature disabled, so the test ran on hosts where
    // flakes were off and then asserted `doctor` said they were on.
    let Ok(nix_out) = Command::new("nix")
        .arg("eval")
        .arg("--expr")
        .arg("1")
        .output()
    else {
        eprintln!("skipping: nix not on PATH");
        return;
    };
    if !nix_out.status.success() {
        eprintln!("skipping: nix present but flakes not enabled on this host");
        return;
    }

    let dir = scratch_project("doctor-nix");
    let out = run(&dir, &["doctor"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_no_unexpected_doctor_failures(&stdout);
    assert!(
        stdout.contains("[PASS] provider: nix") && stdout.contains("flakes enabled"),
        "got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn doctor_reports_manifest_degradation_when_one_is_discoverable() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }
    if Command::new("flox").arg("--version").output().is_err()
        || !devcroft::provider::host_can_build_nix_closures()
    {
        eprintln!("skipping: no usable flox here (not on PATH, or no reachable Nix store)");
        return;
    }

    let dir = scratch_project("doctor-manifest");
    assert!(run(&dir, &["init"]).status.success());

    let out = run(&dir, &["doctor"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_no_unexpected_doctor_failures(&stdout);
    assert!(
        stdout.contains("[PASS] manifest:") || stdout.contains("[WARN] manifest:"),
        "a discoverable manifest should produce a manifest-degradation line, got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `cli` delta spec (add-flox-services): "doctor reports whether
/// listening sockets work".
///
/// Asserts the line exists and is one of the two defined verdicts rather
/// than pinning which — the answer is a genuine property of the host
/// kernel, and a test that demanded "works" would fail correctly-behaving
/// doctor runs on hosts where it does not.
#[test]
fn doctor_reports_whether_listening_sockets_work() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }

    let dir = scratch_project("doctor-listening");
    let stdout = String::from_utf8_lossy(&run(&dir, &["doctor"]).stdout).into_owned();

    let line = stdout
        .lines()
        .find(|l| l.contains("listening sockets:"))
        .unwrap_or_else(|| panic!("doctor must report on listening sockets, got:\n{stdout}"));

    assert!(
        line.starts_with("[PASS]") || line.starts_with("[WARN]") || line.starts_with("[INFO]"),
        "got: {line}"
    );
    // The spec requires the workaround be named *when it cannot bind* —
    // naming it unconditionally would advise dropping egress filtering
    // on hosts that do not need it.
    if line.starts_with("[WARN]") {
        assert!(
            stdout.contains("network.default = \"allow\""),
            "a host that cannot bind must be told the workaround, got:\n{stdout}"
        );
        assert!(
            stdout.contains("egress"),
            "and what the workaround costs, got:\n{stdout}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Task 5.6 / design.md decision 1's stated cost: flox declares, devcroft
/// supervises, so `flox services status` shows nothing for services that
/// are running fine. Silent for a project that declares none — a user
/// with no services does not need to be told who would have supervised
/// them.
#[test]
fn doctor_names_devcroft_as_the_service_supervisor_only_when_services_exist() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }
    if Command::new("flox").arg("--version").output().is_err()
        || !devcroft::provider::host_can_build_nix_closures()
    {
        eprintln!("skipping: no usable flox here (not on PATH, or no reachable Nix store)");
        return;
    }

    let dir = scratch_project("doctor-supervisor");
    if !Command::new("flox")
        .arg("init")
        .current_dir(&dir)
        .output()
        .unwrap()
        .status
        .success()
    {
        eprintln!("skipping: flox init failed");
        return;
    }
    std::fs::write(
        dir.join("devcroft.toml"),
        "[sandbox]\nname = \"doctorsupervisor\"\n",
    )
    .unwrap();

    let without = String::from_utf8_lossy(&run(&dir, &["doctor"]).stdout).into_owned();
    assert!(
        !without.contains("devcroft supervises"),
        "a project declaring no services must not get the supervisor note, got:\n{without}"
    );

    // Into the stock manifest's existing `[services]` table — appending a
    // second one makes the file fail to parse, which would make this pass
    // for the wrong reason.
    let manifest_path = dir.join(".flox/env/manifest.toml");
    let manifest = std::fs::read_to_string(&manifest_path).unwrap();
    std::fs::write(
        &manifest_path,
        manifest.replacen("[services]\n", "[services]\nweb.command = \"true\"\n", 1),
    )
    .unwrap();

    let with = String::from_utf8_lossy(&run(&dir, &["doctor"]).stdout).into_owned();
    assert!(
        with.contains("devcroft supervises") && with.contains("web"),
        "a services-declaring project must be told devcroft supervises them, got:\n{with}"
    );
    assert!(
        with.contains("flox services status"),
        "and specifically that flox's own command will not show them, got:\n{with}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Task 5.5 / proposal.md's Impact: "MVP's command surface stays closed:
/// this change adds **no** new top-level command."
///
/// Pinned as a test rather than checked once, because the pressure this
/// guards against is ongoing — service state riding on `status`/`ps`/
/// `logs` is a deliberate constraint, and `devcroft services` is the
/// obvious thing for a future change to reach for.
///
/// `__`-prefixed modes (`__keeper`, `__bind_probe`)
/// are internal re-exec entry points, not user-facing commands, and are
/// deliberately not part of this set.
#[test]
fn the_top_level_command_surface_stays_closed() {
    const CLOSED_SURFACE: &[&str] = &[
        "init",
        "up",
        "down",
        "rm",
        "status",
        "logs",
        "ps",
        "shell",
        "exec",
        "ssh",
        "proxy",
        "ssh-config",
        "policy",
        "why",
        "doctor",
    ];
    // Verbs a future services change might plausibly add. Each must
    // still be rejected as unknown.
    const MUST_NOT_EXIST: &[&str] = &["services", "service", "restart", "start", "stop", "ports"];

    let dir = scratch_project("closed-surface");

    for cmd in CLOSED_SURFACE {
        let stderr =
            String::from_utf8_lossy(&run(&dir, &[cmd, "--help-nonsense"]).stderr).into_owned();
        assert!(
            !stderr.contains("unknown command"),
            "`{cmd}` is part of the closed MVP surface and must be dispatched, got: {stderr}"
        );
    }

    for cmd in MUST_NOT_EXIST {
        let out = run(&dir, &[cmd]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("unknown command"),
            "`devcroft {cmd}` must not exist — service state rides on \
             status/ps/logs by design, got: {stderr}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// `init` selects `swift` for a SwiftPM package with nothing else present.
///
/// The alternative here is not a better provider — it is a `devcroft.toml`
/// naming `flox` for a project that has no flox environment, which fails
/// on the first `up`.
#[cfg(feature = "research-swift-provider")]
#[test]
fn init_detects_a_swiftpm_package() {
    let dir = scratch_project("swiftpkg");
    std::fs::write(
        dir.join("Package.swift"),
        "// swift-tools-version:5.9\nimport PackageDescription\n\
         let package = Package(name: \"x\")\n",
    )
    .unwrap();
    // Unguarded and Apple-only, so no closure provider can serve it —
    // which is the only case `init` selects `swift` for.
    std::fs::create_dir_all(dir.join("Sources/x")).unwrap();
    std::fs::write(dir.join("Sources/x/main.swift"), "import AppKit\n").unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{out:?}");
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(manifest.env.provider, "swift");

    // Selecting the one provider that fails the qualification test is a
    // trade, and `init` is the moment the user is opted into it. Both
    // costs must be named right there — not left to documentation nobody
    // reads at this point.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("artifact-tier"),
        "init must name the tier it selected; got {stdout:?}"
    );
    assert!(
        stdout.contains("runs Package.swift"),
        "init must say that `up` will run the project's own code; got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// **The ordering assertion, and the one that matters.** `swift` ranks
/// below every closure provider, so a Swift project that also has a real
/// environment keeps the stronger guarantee. Without this, "swift is
/// selected last" is an unverified claim in a comment.
#[test]
fn init_prefers_every_closure_provider_over_a_swift_package() {
    for (label, setup) in [
        (
            "flox",
            &(|d: &std::path::Path| {
                std::fs::create_dir_all(d.join(".flox")).unwrap();
            }) as &dyn Fn(&std::path::Path),
        ),
        ("devbox", &|d: &std::path::Path| {
            std::fs::write(d.join("devbox.json"), "{}").unwrap();
            std::fs::write(d.join("devbox.lock"), "{}").unwrap();
        }),
        ("nix", &|d: &std::path::Path| {
            std::fs::write(
                d.join("flake.nix"),
                "{ description = \"x\"; outputs = { self }: {}; }",
            )
            .unwrap();
            std::fs::write(d.join("flake.lock"), "{}").unwrap();
        }),
    ] {
        let dir = scratch_project(&format!("swiftvs{label}"));
        std::fs::write(
            dir.join("Package.swift"),
            "// swift-tools-version:5.9\nlet package = 0\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("Sources/x")).unwrap();
        std::fs::write(dir.join("Sources/x/main.swift"), "import AppKit\n").unwrap();
        setup(&dir);

        let out = run(&dir, &["init"]);
        assert!(out.status.success(), "{out:?}");
        let (manifest, _) =
            devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
                .unwrap();
        assert_eq!(
            manifest.env.provider, label,
            "a closure provider must win over a SwiftPM package; \
             {label} lost to swift"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// **`init` applies the provider's own gate.** A portable Swift package
/// keeps `flox`, because writing `provider = "swift"` here would generate
/// a manifest that `up` then refuses — the refusal is correct, but meeting
/// it after `init` reported success is a worse way to learn it.
#[cfg(feature = "research-swift-provider")]
#[test]
fn init_keeps_flox_for_a_portable_swift_package() {
    let dir = scratch_project("swiftportable");
    std::fs::write(
        dir.join("Package.swift"),
        "// swift-tools-version:5.9\nlet package = 0\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("Sources/x")).unwrap();
    // The only difference from `init_detects_a_swiftpm_package`.
    std::fs::write(dir.join("Sources/x/main.swift"), "import Foundation\n").unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{out:?}");
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(
        manifest.env.provider, "flox",
        "a portable Swift package is served better by a closure provider"
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("no sign that it needs"),
        "init must say why it did not pick swift; got {stdout:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The guard distinction reaches `init` too: an Apple import behind
/// `#if canImport` means the package is portable with an Apple branch, so
/// it keeps the closure provider.
#[test]
fn init_keeps_flox_when_the_apple_import_is_guarded() {
    let dir = scratch_project("swiftguarded");
    std::fs::write(
        dir.join("Package.swift"),
        "// swift-tools-version:5.9\nlet package = 0\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("Sources/x")).unwrap();
    std::fs::write(
        dir.join("Sources/x/main.swift"),
        "#if canImport(AppKit)\nimport AppKit\n#endif\n",
    )
    .unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{out:?}");
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(manifest.env.provider, "flox");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A Mac app whose Swift is entirely portable still needs Apple platforms
/// to be *produced*, so `init` selects `swift` on the project artifact —
/// the case that a source-only rule got wrong.
#[cfg(feature = "research-swift-provider")]
#[test]
fn init_selects_swift_for_an_apple_deliverable_with_portable_sources() {
    let dir = scratch_project("swiftbundle");
    std::fs::write(
        dir.join("Package.swift"),
        "// swift-tools-version:5.9\nlet package = 0\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("Sources/x")).unwrap();
    std::fs::write(dir.join("Sources/x/main.swift"), "import Foundation\n").unwrap();
    std::fs::write(dir.join("Info.plist"), "<plist/>").unwrap();

    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{out:?}");
    let (manifest, _) =
        devcroft::config::parse(&std::fs::read_to_string(dir.join("devcroft.toml")).unwrap())
            .unwrap();
    assert_eq!(
        manifest.env.provider, "swift",
        "an Info.plist means the deliverable is an Apple bundle, which no closure builds"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The swift arm probes what resolution resolves against — the selected
/// developer directory, the toolchain answering `-print-target-info`, the
/// SDK, and under Xcode the accepted-and-readable license — and never
/// reports the generic flox line for a swift project, which is what it
/// did before the arm existed.
#[cfg(feature = "research-swift-provider")]
#[test]
fn doctor_on_a_swift_project_reports_the_toolchain_and_its_preconditions() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }
    let dir = scratch_project("doctor-swift");
    std::fs::write(dir.join("Package.swift"), "// swift-tools-version:5.9\n").unwrap();
    std::fs::write(
        dir.join("devcroft.toml"),
        "[sandbox]\nname = \"doctorswift\"\n[env]\nprovider = \"swift\"\n",
    )
    .unwrap();

    let stdout = String::from_utf8_lossy(&run(&dir, &["doctor"]).stdout).into_owned();
    assert!(
        !stdout.contains("provider: flox"),
        "a swift project must not get the flox arm; got:\n{stdout}"
    );
    if !cfg!(target_os = "macos") {
        assert!(
            stdout.contains("swift") && stdout.contains("macOS-only")
                || stdout.contains("runs only on macOS"),
            "off macOS the arm reports the platform, not a missing toolchain; got:\n{stdout}"
        );
        return;
    }
    let toolchain_ok = std::process::Command::new("swift")
        .arg("-print-target-info")
        .output()
        .is_ok_and(|o| o.status.success());
    if !toolchain_ok {
        assert!(
            stdout.contains("[FAIL] provider:") || stdout.contains("[WARN] provider:"),
            "without a working toolchain the arm must fail or warn, naming the fix; got:\n{stdout}"
        );
        return;
    }
    let provider_lines: Vec<&str> = stdout.lines().filter(|l| l.contains("provider:")).collect();
    assert!(
        provider_lines.iter().any(|l| l.starts_with("[OK]")
            && (l.contains("Xcode at") || l.contains("Command Line Tools at"))),
        "the developer directory and its flavor must be reported; got:\n{stdout}"
    );
    assert!(
        provider_lines.iter().any(|l| l.contains("Swift version")),
        "the toolchain version must be reported; got:\n{stdout}"
    );
    assert!(
        provider_lines.iter().any(|l| l.contains("SDK")),
        "the SDK must be reported; got:\n{stdout}"
    );
    if provider_lines.iter().any(|l| l.contains("Xcode at")) {
        assert!(
            provider_lines.iter().any(|l| l.contains("license")),
            "under Xcode the license state must be reported; got:\n{stdout}"
        );
    }
}
