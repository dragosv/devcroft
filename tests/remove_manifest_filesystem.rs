//! End-to-end tests for `remove-manifest-filesystem`:
//! - `devcroft init` and `devcroft doctor` (Tasks 2.4, 4.1)
//! - D3 project-root baseline-denial overlap refusal (Task 3.3)
//! - D6 implicit name resolution on legacy manifests (Task 2.3)
//! - D7 legacy artifact & unverified artifact warnings / `policy` / `why` (Tasks 3.5, 3.9, 4.2)
//! - D11 effective-grant overlap checks at the provider layer (Task 3.10)
//! - D12 rebuilt X.509-only trust store inside the sandbox (Task 3.7)
//! - Boundary denied vs permitted controls (Task 7.2)

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn devcroft_bin() -> &'static str {
    env!("CARGO_BIN_EXE_devcroft")
}

fn run_in(cwd: &Path, home: Option<&Path>, args: &[&str]) -> Output {
    let mut cmd = Command::new(devcroft_bin());
    cmd.args(args)
        .current_dir(cwd)
        .env("DEVCROFT_KEEPER_EXE", devcroft_bin())
        .stdin(Stdio::null());
    if let Some(home) = home {
        cmd.env("HOME", home);
    }
    cmd.output().unwrap()
}

fn combined(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn init_writes_no_filesystem_section() {
    let dir = std::env::temp_dir()
        .join(format!("devcroft-rmfs-init-{}", std::process::id()))
        .join("initnofs");
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    std::fs::create_dir_all(&dir).unwrap();

    let out = run_in(&dir, None, &["init"]);
    assert!(out.status.success(), "{}", combined(&out));

    let manifest = std::fs::read_to_string(dir.join("devcroft.toml")).unwrap();
    assert!(
        !manifest.contains("[filesystem]"),
        "devcroft init must write no [filesystem] string (commented or not):\n{manifest}"
    );
    devcroft::config::parse(&manifest).expect("generated manifest must parse");

    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn doctor_refuses_legacy_filesystem_with_exit_2() {
    let dir = std::env::temp_dir().join(format!("devcroft-rmfs-doctor-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("devcroft.toml"),
        "[sandbox]\nname = \"doclegacy\"\n[filesystem]\nallow = [\".\"]\n",
    )
    .unwrap();

    let out = run_in(&dir, None, &["doctor"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{}", combined(&out));
    assert!(stderr.contains("[filesystem]"), "{stderr}");
    assert!(stderr.contains("config:"), "{stderr}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn d3_project_root_overlapping_baseline_denials_is_refused() {
    let base = std::env::temp_dir().join(format!("devcroft-rmfs-d3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);

    // 1. Fresh home with no `.ssh` and no `.local/share/devcroft`: still refused,
    //    and no data directory is created.
    let fresh_home = base.join("fresh-home");
    std::fs::create_dir_all(&fresh_home).unwrap();
    std::fs::write(
        fresh_home.join("devcroft.toml"),
        "[sandbox]\nname = \"d3fresh\"\n",
    )
    .unwrap();

    for args in [
        &["policy", "--render"][..],
        &["why", "--path", "foo", "--op", "read"][..],
        &["up"][..],
    ] {
        let out = run_in(&fresh_home, Some(&fresh_home), args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", combined(&out));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("config:"), "{args:?}: {stderr}");
        assert!(
            !fresh_home.join(".local/share/devcroft").exists(),
            "{args:?}: refusal created data directory"
        );
    }

    // 2. Home with `.ssh`, nested `$HOME/.ssh/proj`, and a symlink pointing there.
    let ssh_home = base.join("ssh-home");
    let ssh_proj = ssh_home.join(".ssh/proj");
    let symlink_proj = base.join("symlink-to-ssh-proj");
    std::fs::create_dir_all(&ssh_proj).unwrap();
    std::fs::write(ssh_home.join(".ssh/id_rsa"), "PRIVATE").unwrap();
    std::fs::write(
        ssh_proj.join("devcroft.toml"),
        "[sandbox]\nname = \"d3ssh\"\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(&ssh_proj, &symlink_proj).unwrap();

    for root in [&ssh_proj, &symlink_proj] {
        for args in [
            &["policy", "--render"][..],
            &["why", "--path", "foo", "--op", "read"][..],
            &["up"][..],
        ] {
            let out = run_in(root, Some(&ssh_home), args);
            assert_eq!(
                out.status.code(),
                Some(2),
                "root={} {args:?}: {}",
                root.display(),
                combined(&out)
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("config:"),
                "root={} {args:?}: {stderr}",
                root.display()
            );
        }
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(feature = "test-support")]
mod live_tests {
    use super::*;
    use devcroft::config::parse;
    use devcroft::lifecycle::{
        StatePaths, UpError, UpOptions, UpOutcome, down, policy_digest, read_meta, rm,
    };
    use devcroft::policy::Origin;
    use devcroft::provider::{ProviderEntry, ProviderError, Resolution, ServiceSupport, Tier};
    use devcroft::services::{PolicyArtifact, policy_artifact};
    use devcroft::test_support::up_with_provider;
    use std::collections::BTreeMap;

    /// Beside the build's artifacts; see `common::row_shell_path` for why
    /// not relative to the test binary.
    fn test_shell_bin() -> Option<PathBuf> {
        let candidate = std::path::Path::new(env!("CARGO_BIN_EXE_devcroft"))
            .parent()?
            .join("examples")
            .join("test-row-sh");
        candidate.is_file().then_some(candidate)
    }

    struct CustomProvider {
        bin_dir: PathBuf,
        grants: Vec<String>,
        env: BTreeMap<String, String>,
    }

    impl CustomProvider {
        fn new(bin_dir: PathBuf) -> Self {
            Self {
                grants: vec![bin_dir.to_string_lossy().into_owned()],
                env: BTreeMap::from([("PATH".to_owned(), bin_dir.to_string_lossy().into_owned())]),
                bin_dir,
            }
        }
    }

    impl ProviderEntry for CustomProvider {
        fn resolve(&self, _: &Path) -> Result<Resolution, ProviderError> {
            let _ = &self.bin_dir;
            Ok(Resolution {
                env: self.env.clone(),
                unset: Vec::new(),
                read_only_grants: self.grants.clone(),
                activation_script: None,
                services: ServiceSupport::Unsupported,
                ran_activation_hook: false,
            })
        }

        fn fingerprint(&self, _: &Path) -> Result<String, ProviderError> {
            Ok("rmfs-live-fp".to_owned())
        }

        fn static_name(&self) -> &'static str {
            "nix"
        }

        fn tier(&self) -> Tier {
            Tier::Closure
        }

        fn untrusted_checkout_policy(&self) -> devcroft::provider::UntrustedProviderPolicy {
            devcroft::provider::UntrustedProviderPolicy::Allowed
        }
    }

    struct ScratchSandbox {
        base: PathBuf,
        project: PathBuf,
        bin_dir: PathBuf,
        name: String,
    }

    impl ScratchSandbox {
        fn new(tag: &str) -> Option<Self> {
            if !devcroft::policy::backend_supported() {
                eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
                return None;
            }
            let Some(shell) = test_shell_bin() else {
                eprintln!(
                    "skipping: examples/test-row-sh is not built; run `cargo build --example test-row-sh --features test-support`"
                );
                return None;
            };
            unsafe {
                std::env::set_var("DEVCROFT_KEEPER_EXE", devcroft_bin());
            }

            let pid = std::process::id();
            // Shell dir lives under CARGO_TARGET_TMPDIR (not `/tmp`), matching common/mod.rs.
            let base =
                PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rmfs-live-{tag}-{pid}"));
            let _ = std::fs::remove_dir_all(&base);
            let bin_dir = base.join("bin");
            let project = base.join("project");
            std::fs::create_dir_all(&bin_dir).unwrap();
            std::fs::create_dir_all(&project).unwrap();
            let base = base.canonicalize().unwrap();
            let bin_dir = bin_dir.canonicalize().unwrap();
            let project = project.canonicalize().unwrap();

            let dest_sh = bin_dir.join("sh");
            std::fs::hard_link(&shell, &dest_sh)
                .or_else(|_| std::fs::copy(&shell, &dest_sh).map(|_| ()))
                .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dest_sh, std::fs::Permissions::from_mode(0o755));
            }
            let name = format!("rmfs{tag}{pid}");
            if let Ok(paths) = StatePaths::new(&name) {
                let _ = std::fs::remove_dir_all(&paths.root);
                let _ = std::fs::remove_file(&paths.lifecycle_lock);
            }
            std::fs::write(
                project.join("devcroft.toml"),
                format!("[sandbox]\nname = {name:?}\n"),
            )
            .unwrap();
            {
                let loaded = devcroft::config::load_verified_at(&project).unwrap();
                devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns())
                    .unwrap();
            }

            Some(Self {
                base,
                project,
                bin_dir,
                name,
            })
        }

        fn provider(&self) -> CustomProvider {
            CustomProvider::new(self.bin_dir.clone())
        }

        fn up_with(
            &self,
            opts: &UpOptions,
            provider: &dyn ProviderEntry,
        ) -> Result<UpOutcome, UpError> {
            let text = std::fs::read_to_string(self.project.join("devcroft.toml")).unwrap();
            let (manifest, _) = parse(&text).unwrap();
            up_with_provider(&manifest, &self.project, opts, provider)
        }
    }

    impl Drop for ScratchSandbox {
        fn drop(&mut self) {
            let _ = down(&self.name);
            let _ = rm(&self.name);
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn d6_implicit_name_resolution_with_legacy_manifest() {
        let Some(sbx) = ScratchSandbox::new("d6") else {
            return;
        };
        // Start untrusted so adding legacy `[filesystem]` while healthy still
        // attaches and tests D6 implicit name resolution rather than D8 drift refusal.
        let _ = devcroft::trust::revoke(&sbx.project);
        assert_eq!(
            sbx.up_with(&UpOptions::default(), &sbx.provider()).unwrap(),
            UpOutcome::Started
        );

        // Add legacy `[filesystem]` while sandbox is healthy.
        std::fs::write(
            sbx.project.join("devcroft.toml"),
            format!(
                "[sandbox]\nname = {:?}\n[filesystem]\nread = [\"/opt/data\"]\n",
                sbx.name
            ),
        )
        .unwrap();

        let exec_ok = run_in(&sbx.project, None, &["exec", "--", "true"]);
        assert!(exec_ok.status.success(), "{}", combined(&exec_ok));

        let logs_ok = run_in(&sbx.project, None, &["logs"]);
        assert!(logs_ok.status.success(), "{}", combined(&logs_ok));

        let down_ok = run_in(&sbx.project, None, &["down"]);
        assert!(down_ok.status.success(), "{}", combined(&down_ok));

        // While stopped with legacy `[filesystem]`, auto-up fails at config exit 2,
        // whereas `--no-up` fails as stopped without parsing the removed section.
        let auto_up_fail = run_in(&sbx.project, None, &["exec", "--", "true"]);
        assert_eq!(
            auto_up_fail.status.code(),
            Some(2),
            "{}",
            combined(&auto_up_fail)
        );
        assert!(
            String::from_utf8_lossy(&auto_up_fail.stderr).contains("[filesystem]"),
            "{}",
            combined(&auto_up_fail)
        );

        let no_up_fail = run_in(&sbx.project, None, &["exec", "--no-up", "--", "true"]);
        assert!(!no_up_fail.status.success());
        assert!(
            !String::from_utf8_lossy(&no_up_fail.stderr).contains("[filesystem]"),
            "{}",
            combined(&no_up_fail)
        );

        // `rm --yes` succeeds without and with explicit name.
        let rm_implicit = run_in(&sbx.project, None, &["rm", "--yes"]);
        assert!(rm_implicit.status.success(), "{}", combined(&rm_implicit));

        // Re-create state dir empty and confirm explicit-name `rm --yes` too.
        let paths = StatePaths::new(&sbx.name).unwrap();
        std::fs::create_dir_all(&paths.root).unwrap();
        let rm_explicit = run_in(&sbx.project, None, &["rm", &sbx.name, "--yes"]);
        assert!(rm_explicit.status.success(), "{}", combined(&rm_explicit));
    }

    #[test]
    fn d7_legacy_artifact_and_lost_artifact_behavior() {
        let Some(sbx) = ScratchSandbox::new("d7") else {
            return;
        };
        assert_eq!(
            sbx.up_with(&UpOptions::default(), &sbx.provider()).unwrap(),
            UpOutcome::Started
        );

        let paths = StatePaths::new(&sbx.name).unwrap();
        let artifact_path = policy_artifact(&sbx.project, &sbx.name);

        // Inject recorded legacy rules (`manifest:filesystem.read`) and update digest.
        let bytes = std::fs::read(&artifact_path).unwrap();
        let mut artifact: PolicyArtifact = serde_json::from_slice(&bytes).unwrap();
        // Simulate an artifact written by the previous release: `~/.ssh` granted
        // by `[filesystem]` and therefore absent from `filesystem_deny`.
        artifact
            .policy
            .filesystem_deny
            .retain(|r| r.value != "~/.ssh");
        artifact.policy = artifact
            .policy
            .with_read("/opt/data", Origin::Manifest("filesystem.read"))
            .with_read("~/.ssh", Origin::Manifest("filesystem.read"));
        let updated = serde_json::to_vec_pretty(&artifact).unwrap();
        std::fs::write(&artifact_path, &updated).unwrap();
        let mut meta = read_meta(&paths.meta).unwrap().unwrap();
        meta.policy_digest = Some(policy_digest(&updated));
        std::fs::write(&paths.meta, serde_json::to_vec_pretty(&meta).unwrap()).unwrap();

        let status_out = run_in(&sbx.project, None, &["status"]);
        assert!(status_out.status.success(), "{}", combined(&status_out));
        let status_stdout = String::from_utf8_lossy(&status_out.stdout);
        let legacy_lines: Vec<_> = status_stdout
            .lines()
            .filter(|l| l.contains("[filesystem]") && l.contains("devcroft up --recreate"))
            .collect();
        assert_eq!(legacy_lines.len(), 1, "{status_stdout}");

        let up_out = run_in(&sbx.project, None, &["up"]);
        assert!(up_out.status.success(), "{}", combined(&up_out));
        let up_stdout = String::from_utf8_lossy(&up_out.stdout);
        assert_eq!(
            up_stdout
                .lines()
                .filter(|l| l.contains("[filesystem]") && l.contains("devcroft up --recreate"))
                .count(),
            1,
            "{up_stdout}"
        );

        let render_out = run_in(&sbx.project, None, &["policy", "--render"]);
        assert!(render_out.status.success(), "{}", combined(&render_out));
        let render_stdout = String::from_utf8_lossy(&render_out.stdout);
        assert!(render_stdout.contains("/opt/data"), "{render_stdout}");
        assert!(
            render_stdout.contains("manifest:filesystem.read"),
            "{render_stdout}"
        );

        let why_ssh = run_in(
            &sbx.project,
            None,
            &["why", "--path", "~/.ssh/id_rsa", "--op", "read"],
        );
        assert!(why_ssh.status.success(), "{}", combined(&why_ssh));
        let why_ssh_out = String::from_utf8_lossy(&why_ssh.stdout);
        assert!(why_ssh_out.contains("ALLOWED"), "{why_ssh_out}");
        assert!(
            why_ssh_out.contains("manifest:filesystem.read"),
            "{why_ssh_out}"
        );

        // Delete the recorded policy artifact while the sandbox is still running.
        std::fs::remove_file(&artifact_path).unwrap();

        let render_lost = run_in(&sbx.project, None, &["policy", "--render"]);
        assert_eq!(
            render_lost.status.code(),
            Some(1),
            "{}",
            combined(&render_lost)
        );
        let render_lost_err = String::from_utf8_lossy(&render_lost.stderr);
        assert!(render_lost_err.contains("incomplete"), "{render_lost_err}");
        assert!(render_lost_err.contains("policy.json"), "{render_lost_err}");

        let why_lost = run_in(
            &sbx.project,
            None,
            &["why", "--path", "/opt/data", "--op", "read"],
        );
        assert_eq!(why_lost.status.code(), Some(1), "{}", combined(&why_lost));
        let why_lost_out = String::from_utf8_lossy(&why_lost.stdout);
        assert!(why_lost_out.starts_with("UNKNOWN"), "{why_lost_out}");
        assert!(why_lost_out.contains("policy.json"), "{why_lost_out}");

        let status_lost = run_in(&sbx.project, None, &["status"]);
        assert!(status_lost.status.success(), "{}", combined(&status_lost));
        let status_lost_out = String::from_utf8_lossy(&status_lost.stdout);
        assert_eq!(
            status_lost_out
                .lines()
                .filter(|l| l.contains("cannot confirm")
                    && l.contains("policy.json")
                    && l.contains("devcroft up --recreate"))
                .count(),
            1,
            "{status_lost_out}"
        );

        // Recreate cleanly: warning disappears, and `~/.ssh` is DENIED (`baseline`).
        assert_eq!(
            sbx.up_with(
                &UpOptions {
                    recreate: true,
                    ..UpOptions::default()
                },
                &sbx.provider()
            )
            .unwrap(),
            UpOutcome::Recreated
        );
        let status_recreated = run_in(&sbx.project, None, &["status"]);
        assert!(
            status_recreated.status.success(),
            "{}",
            combined(&status_recreated)
        );
        assert!(
            !String::from_utf8_lossy(&status_recreated.stdout).contains("[filesystem]"),
            "{}",
            combined(&status_recreated)
        );
        let why_ssh_after = run_in(
            &sbx.project,
            None,
            &["why", "--path", "~/.ssh/id_rsa", "--op", "read"],
        );
        assert!(
            why_ssh_after.status.success(),
            "{}",
            combined(&why_ssh_after)
        );
        let why_ssh_after_out = String::from_utf8_lossy(&why_ssh_after.stdout);
        assert!(why_ssh_after_out.contains("DENIED"), "{why_ssh_after_out}");
        assert!(
            why_ssh_after_out.contains("baseline"),
            "{why_ssh_after_out}"
        );
    }

    #[test]
    fn d11_effective_grant_overlap_and_permitted_control() {
        let Some(home_str) = std::env::var_os("HOME") else {
            eprintln!("skipping: HOME is unset");
            return;
        };
        let home = PathBuf::from(home_str);

        // 1. Provider grant is a symlink to `~/.aws` -> refused at layer `provider`, no keeper started.
        if let Some(sbx) = ScratchSandbox::new("d11aws") {
            let link = sbx.base.join("aws-link");
            std::os::unix::fs::symlink(home.join(".aws"), &link).unwrap();
            let mut provider = sbx.provider();
            provider.grants.push(link.to_string_lossy().into_owned());

            let err = sbx.up_with(&UpOptions::default(), &provider).unwrap_err();
            assert!(
                matches!(err, UpError::Provider(_)),
                "expected provider layer error: {err}"
            );
            assert!(err.to_string().contains("~/.aws"), "{err}");
            let paths = StatePaths::new(&sbx.name).unwrap();
            assert!(
                !matches!(
                    devcroft::lifecycle::health(&paths),
                    Ok(devcroft::lifecycle::Health::Healthy(_))
                ),
                "no keeper may start after D11 refusal"
            );
        }

        // 2. Provider grant equals `~/.local/share/devcroft` -> refused, no keeper started.
        if let Some(sbx) = ScratchSandbox::new("d11data") {
            let mut provider = sbx.provider();
            provider.grants.push(
                home.join(".local/share/devcroft")
                    .to_string_lossy()
                    .into_owned(),
            );

            let err = sbx.up_with(&UpOptions::default(), &provider).unwrap_err();
            assert!(
                matches!(err, UpError::Provider(_)),
                "expected provider layer error: {err}"
            );
            let paths = StatePaths::new(&sbx.name).unwrap();
            assert!(
                !matches!(
                    devcroft::lifecycle::health(&paths),
                    Ok(devcroft::lifecycle::Health::Healthy(_))
                ),
                "no keeper may start after D11 refusal"
            );
        }

        // 3. Permitted control: a provider grant under `HOME` beside denied paths starts cleanly.
        if let Some(sbx) = ScratchSandbox::new("d11safe") {
            let safe_dir = home.join(format!(".devcroft-d11-safe-{}", std::process::id()));
            struct CleanupDir(PathBuf);
            impl Drop for CleanupDir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let _guard = CleanupDir(safe_dir.clone());
            std::fs::create_dir_all(&safe_dir).unwrap();
            let mut provider = sbx.provider();
            provider
                .grants
                .push(safe_dir.to_string_lossy().into_owned());

            assert_eq!(
                sbx.up_with(&UpOptions::default(), &provider).unwrap(),
                UpOutcome::Started
            );
        }
    }

    #[test]
    fn d12_trust_store_rebuilt_bundle_strips_extra_bytes_inside_sandbox() {
        let Some(sbx) = ScratchSandbox::new("d12") else {
            return;
        };
        let key = rcgen::KeyPair::generate().unwrap();
        let params = rcgen::CertificateParams::new(vec!["ca.example".to_owned()]).unwrap();
        let cert = params.self_signed(&key).unwrap();
        let cert_pem = pem::encode(&pem::Pem::new("CERTIFICATE", cert.der().to_vec()));

        let host_bundle = std::env::temp_dir().join(format!(
            "devcroft-rmfs-d12-hostca-{}.pem",
            std::process::id()
        ));
        struct CleanupFile(PathBuf);
        impl Drop for CleanupFile {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _bundle_guard = CleanupFile(host_bundle.clone());
        std::fs::write(
            &host_bundle,
            format!(
                "# DEVCROFT_SECRET_CANARY\n{cert_pem}\n\
                 -----BEGIN BOGUS BLOCK-----\nAAAA\n-----END BOGUS BLOCK-----\n"
            ),
        )
        .unwrap();

        let mut provider = sbx.provider();
        provider.env.insert(
            "SSL_CERT_FILE".to_owned(),
            host_bundle.to_string_lossy().into_owned(),
        );
        assert_eq!(
            sbx.up_with(&UpOptions::default(), &provider).unwrap(),
            UpOutcome::Started
        );

        let script = format!(
            "test -n \"$SSL_CERT_FILE\" && \
             test \"$SSL_CERT_FILE\" != {host:?} && \
             cat \"$SSL_CERT_FILE\" > ./rebuilt.out && \
             if (echo overwrite >> \"$SSL_CERT_FILE\") 2>/dev/null; then echo WRITABLE; else echo READONLY; fi",
            host = host_bundle.to_string_lossy()
        );
        let out = run_in(&sbx.project, None, &["exec", "--", "sh", "-c", &script]);
        assert!(out.status.success(), "{}", combined(&out));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout.trim(), "READONLY", "{stdout}");

        let rebuilt = std::fs::read_to_string(sbx.project.join("rebuilt.out")).unwrap();
        assert!(rebuilt.contains("-----BEGIN CERTIFICATE-----"), "{rebuilt}");
        assert!(
            !rebuilt.contains("DEVCROFT_SECRET_CANARY"),
            "non-certificate bytes survived into sandbox: {rebuilt}"
        );
    }

    #[test]
    fn boundary_denied_operations_and_permitted_controls() {
        let Some(sbx) = ScratchSandbox::new("boundary") else {
            return;
        };
        let outside = sbx.base.join("outside-file.txt");
        std::fs::write(&outside, "outside").unwrap();

        assert_eq!(
            sbx.up_with(&UpOptions::default(), &sbx.provider()).unwrap(),
            UpOutcome::Started
        );

        // Permitted control: writing inside workspace succeeds.
        let inside = sbx.project.join("inside-file.txt");
        let allow_out = run_in(
            &sbx.project,
            None,
            &[
                "exec",
                "--",
                "sh",
                "-c",
                &format!("echo ok > {:?}", inside.to_string_lossy()),
            ],
        );
        assert!(allow_out.status.success(), "{}", combined(&allow_out));
        assert_eq!(std::fs::read_to_string(&inside).unwrap().trim(), "ok");

        // Denied: writing outside workspace fails.
        let deny_write = run_in(
            &sbx.project,
            None,
            &[
                "exec",
                "--",
                "sh",
                "-c",
                &format!("echo nope > {:?}", outside.to_string_lossy()),
            ],
        );
        assert!(
            !deny_write.status.success(),
            "write outside workspace succeeded: {}",
            combined(&deny_write)
        );
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside");

        // Denied: reading host ~/.ssh and ~/.local/share/devcroft fails.
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            for target in [home.join(".ssh"), home.join(".local/share/devcroft")] {
                if !target.exists() {
                    continue;
                }
                let cmd = if target.is_dir() {
                    format!("ls -A {:?}", target.to_string_lossy())
                } else {
                    format!("cat {:?}", target.to_string_lossy())
                };
                let deny_read = run_in(&sbx.project, None, &["exec", "--", "sh", "-c", &cmd]);
                assert!(
                    !deny_read.status.success(),
                    "reading {} inside sandbox succeeded: {}",
                    target.display(),
                    combined(&deny_read)
                );
            }
        }
    }
}
