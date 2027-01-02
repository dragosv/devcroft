use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use devcroft::vm::{
    ArtifactEntry, ComponentHealth, GuestTarget, RuntimeGrantStore, RuntimeKind,
    RuntimeSelectionSource, TrustedArtifactManifestV1, TrustedArtifactsV1, VmAdapter,
    VmCliMetadata, VmHealthBreakdown, VmSshKeyMaterial, VmStateRecordV1,
    contract::CONTRACT_SCHEMA_V1, save_vm_state, sha256_file_hex,
};

fn devcroft_bin() -> &'static str {
    env!("CARGO_BIN_EXE_devcroft")
}

struct TempHarness {
    root: PathBuf,
    home: PathBuf,
    xdg_config: PathBuf,
    sandbox_to_cleanup: Option<String>,
}

impl TempHarness {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root =
            std::env::temp_dir().join(format!("dc-vm-cli-{tag}-{}-{nanos}", std::process::id()));
        Self::at(root)
    }

    /// A harness whose root is short enough for a native sandbox's unix
    /// sockets (macOS `SUN_LEN`, 104 bytes), which the per-user `TMPDIR`
    /// under `/var/folders` is not.
    fn new_short(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        Self::at(PathBuf::from(format!(
            "/private/tmp/dc-{tag}-{:x}{nanos:x}",
            std::process::id()
        )))
    }

    fn at(root: PathBuf) -> Self {
        let home = root.join("home");
        let xdg_config = root.join("xdg-config");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&xdg_config).unwrap();
        Self {
            root,
            home,
            xdg_config,
            sandbox_to_cleanup: None,
        }
    }

    fn run_in(&self, cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(devcroft_bin());
        cmd.args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("DEVCROFT_TEST_VM_BUNDLE_TOOLCHAIN", "1")
            .env_remove("DEVCROFT_VM_MANIFEST")
            .env_remove("DEVCROFT_VM_ROLLBACK");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("execute devcroft binary")
    }

    /// `run_in` with `input` on the command's stdin (a piped, non-terminal
    /// session, as a script would drive `devcroft shell`).
    fn run_in_with_stdin(&self, cwd: &Path, args: &[&str], input: &str) -> Output {
        use std::io::Write as _;
        let mut child = Command::new(devcroft_bin())
            .args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("DEVCROFT_TEST_VM_BUNDLE_TOOLCHAIN", "1")
            .env_remove("DEVCROFT_VM_MANIFEST")
            .env_remove("DEVCROFT_VM_ROLLBACK")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("execute devcroft binary");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .expect("write stdin");
        child.wait_with_output().expect("wait for devcroft")
    }

    /// Approve the checkout's exact manifest, as a user does before their own
    /// credentials reach it.
    fn trust(&self, proj: &Path) {
        let sha = sha256_file_hex(&proj.join("devcroft.toml")).unwrap();
        let out = self.run_in(proj, &["trust", "--yes", "--sha256", &sha], &[]);
        assert!(
            out.status.success(),
            "trust failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Accept the project's VM egress hosts and forwarded names, as a user
    /// does with `devcroft runtime grant` before `up --vm`.
    fn grant(&self, proj: &Path) {
        let out = self.run_in(proj, &["runtime", "grant", "--yes"], &[]);
        assert!(
            out.status.success(),
            "runtime grant failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

impl Drop for TempHarness {
    fn drop(&mut self) {
        if let Some(name) = &self.sandbox_to_cleanup {
            let _ = Command::new(devcroft_bin())
                .args(["rm", name, "--yes"])
                .env("HOME", &self.home)
                .env("XDG_CONFIG_HOME", &self.xdg_config)
                .output();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_project_manifest(dir: &Path, name: &str, provider: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join("devcroft.toml"),
        format!("[sandbox]\nname = {name:?}\n\n[env]\nprovider = {provider:?}\n"),
    )
    .unwrap();
}

#[test]
fn runtime_grants_cli_roundtrip() {
    let h = TempHarness::new("grants");
    let proj = h.root.join("myproj");
    write_project_manifest(&proj, "myproj", "flox");

    let st = h.run_in(&proj, &["runtime", "status"], &[]);
    assert_eq!(
        st.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&st.stderr)
    );
    let st_out = String::from_utf8_lossy(&st.stdout);
    assert!(st_out.contains("default-runtime: process"), "{st_out}");
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    assert!(
        st_out.contains("qualified-opt-in (libkrun -> linux-arm64"),
        "{st_out}"
    );

    let ls_empty = h.run_in(&proj, &["runtime", "grant", "list"], &[]);
    assert_eq!(ls_empty.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ls_empty.stdout).contains("no runtime grants"));

    let grant_te = h.run_in(
        &proj,
        &[
            "runtime",
            "grant",
            "trusted-editor",
            "--project",
            proj.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(
        grant_te.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&grant_te.stderr)
    );

    let grants_path = h.xdg_config.join("devcroft/runtime-grants.toml");
    assert!(grants_path.is_file());
    assert_eq!(
        fs::metadata(&grants_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Granting trusted-editor must NOT elevate runtime to native.
    let store = RuntimeGrantStore::load_from(&grants_path).unwrap();
    let id = devcroft::vm::ProjectIdentity::from_root(&proj).unwrap();
    assert!(store.has_trusted_editor_grant(&id));
    assert!(!store.has_native_grant(&id));

    let grant_native = h.run_in(
        &proj,
        &[
            "runtime",
            "grant",
            "native",
            "--project",
            proj.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(grant_native.status.code(), Some(0));

    let ls = h.run_in(&proj, &["runtime", "grant", "list"], &[]);
    assert_eq!(ls.status.code(), Some(0));
    let ls_out = String::from_utf8_lossy(&ls.stdout);
    assert!(ls_out.contains("runtime=native"), "{ls_out}");
    assert!(ls_out.contains("trusted_editor=yes"), "{ls_out}");
}

/// `align-vm-runtime-with-native` 4.4: a provider VM mode can't prepare, or a
/// lock without the guest's system, is refused by name before anything starts.
#[test]
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn up_vm_refuses_unprepared_providers_and_darwin_only_locks_by_name() {
    let h = TempHarness::new("provider-refusals");
    let refused = |name: &str, provider: &str, files: &[(&str, &str)]| {
        let proj = h.root.join(name);
        write_project_manifest(&proj, name, provider);
        for (file, text) in files {
            fs::write(proj.join(file), text).unwrap();
        }
        let out = h.run_in(
            &proj,
            &["up", "--vm"],
            &[("DEVCROFT_TEST_VM_BUNDLE_TOOLCHAIN", "0")],
        );
        let text = stdout_and_stderr(&out);
        assert_eq!(out.status.code(), Some(3), "{provider}: {text}");
        assert!(text.contains(&format!("provider `{provider}`")), "{text}");
        text
    };
    let text = refused("floxvm", "flox", &[]);
    assert!(text.contains(".flox/env/manifest.lock"), "{text}");
    fs::create_dir_all(h.root.join("floxmac/.flox/env")).unwrap();
    let text = refused(
        "floxmac",
        "flox",
        &[
            (
                ".flox/env/manifest.toml",
                "version = 1\n[install]\njq.pkg-path = \"jq\"\n[options]\nsystems = [\"aarch64-linux\"]\n",
            ),
            (
                ".flox/env/manifest.lock",
                r#"{"manifest": {"options": {"systems": ["aarch64-linux"]}},
                    "packages": [{"install_id": "jq", "system": "aarch64-darwin"}]}"#,
            ),
        ],
    );
    assert!(text.contains("aarch64-linux"), "{text}");
    let text = refused(
        "darwinlock",
        "devbox",
        &[
            ("devbox.json", r#"{"packages": ["jq@latest"]}"#),
            (
                "devbox.lock",
                r#"{"packages": {"jq@latest": {"systems": {"aarch64-darwin": {}}}}}"#,
            ),
        ],
    );
    assert!(text.contains("aarch64-linux"), "{text}");
    let text = refused("nolock", "nix", &[("flake.nix", "{ }")]);
    assert!(text.contains("flake.lock"), "{text}");
}

#[test]
fn up_vm_refuses_swift_repo_manifest_and_rollback() {
    let h = TempHarness::new("refusals");

    // 1. Darwin-only `swift` provider fails closed under `--vm`: in standard builds
    // at layer `config` (`exclude-swift-from-standard-build`, exit 2), and in
    // research builds at layer `provider` (exit 3).
    let swift_proj = h.root.join("swiftproj");
    write_project_manifest(&swift_proj, "swiftproj", "swift");
    let res_swift = h.run_in(&swift_proj, &["up", "--vm"], &[]);
    let expected_swift_code = if cfg!(feature = "research-swift-provider") {
        Some(3)
    } else {
        Some(2)
    };
    assert_eq!(
        res_swift.status.code(),
        expected_swift_code,
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&res_swift.stdout),
        String::from_utf8_lossy(&res_swift.stderr)
    );
    assert!(
        !h.home
            .join(".local/share/devcroft/swiftproj/meta.json")
            .exists(),
        "swift VM refusal must never fall back to native state"
    );

    // 2. Rollback policy blocks new VM creation fail-closed (backend layer -> exit 4).
    let proj = h.root.join("floxproj");
    write_project_manifest(&proj, "floxproj", "flox");
    let res_rollback = h.run_in(&proj, &["up", "--vm"], &[("DEVCROFT_VM_ROLLBACK", "1")]);
    assert_eq!(
        res_rollback.status.code(),
        Some(4),
        "stderr: {}",
        String::from_utf8_lossy(&res_rollback.stderr)
    );

    // 3. Repo-local bootstrap manifest is refused by packaged_layout (on qualified host -> exit 4).
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let repo_bundle = proj.join("evil-bundle/2026.11.1");
        fs::create_dir_all(&repo_bundle).unwrap();
        let sha = "1111111111111111111111111111111111111111111111111111111111111111";
        let sig = "22222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222";
        let art = |rel: &str| ArtifactEntry {
            relative_path: rel.into(),
            sha256: sha.into(),
            size_bytes: 64,
            license_id: "Apache-2.0".into(),
            source_url: "https://example.invalid/art".into(),
        };
        let manifest = TrustedArtifactManifestV1 {
            schema: CONTRACT_SCHEMA_V1,
            manifest_version: "2026.11.1".into(),
            min_compatible_controller: "0.0.1".into(),
            max_compatible_controller: "9.9.9".into(),
            publisher_key_id: "k1".into(),
            signature_ed25519: sig.into(),
            target: GuestTarget::LinuxArm64,
            artifacts: TrustedArtifactsV1 {
                helper: art("helper"),
                kernel: art("Image"),
                initramfs: art("initramfs.cpio"),
                runtime_image: art("runtime.img"),
                preparation_image: art("prep.img"),
                license_inventory: art("LICENSES.txt"),
                workload: None,
                data_seed: None,
                store_seed: None,
            },
        };
        let manifest_path = proj.join("evil-bundle/manifest.json");
        fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let res_repo = h.run_in(
            &proj,
            &[
                "up",
                "--vm",
                "--vm-manifest",
                manifest_path.to_str().unwrap(),
            ],
            &[],
        );
        assert_eq!(
            res_repo.status.code(),
            Some(4),
            "stderr: {}",
            String::from_utf8_lossy(&res_repo.stderr)
        );
        let stderr = String::from_utf8_lossy(&res_repo.stderr);
        assert!(stderr.contains("inside repository root"), "{stderr}");
    }
}

#[test]
fn vm_ssh_config_gates_on_trusted_editor_grant_and_preserves_native_default() {
    let h = TempHarness::new("ssh-gate");
    let proj = h.root.join("vm-editor-proj");
    fs::create_dir_all(&proj).unwrap();

    // Native `ssh-config` remains unaffected and emits `Host *.devcroft`.
    let native_cfg = h.run_in(&proj, &["ssh-config"], &[]);
    assert_eq!(native_cfg.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&native_cfg.stdout).contains("Host *.devcroft"),
        "{}",
        String::from_utf8_lossy(&native_cfg.stdout)
    );

    // Seed synthetic VM state + keys inside isolated HOME.
    let ctrl = h.home.join(".local/share/devcroft/eddemo/vm-ctrl");
    let inst = h.home.join(".local/share/devcroft/eddemo/vm-inst");
    fs::create_dir_all(&ctrl).unwrap();
    fs::create_dir_all(&inst).unwrap();
    let keys = VmSshKeyMaterial::generate(&ctrl, "eddemo.devcroft", &"a".repeat(32)).unwrap();

    let state = VmStateRecordV1 {
        schema: CONTRACT_SCHEMA_V1,
        runtime_kind: RuntimeKind::Vm {
            target: GuestTarget::LinuxArm64,
            adapter: VmAdapter::Libkrun,
        },
        selection_source: RuntimeSelectionSource::ExplicitOptIn,
        instance_generation: 1,
        host_process: None,
        private_disk_id: "vm-state-eddemo".into(),
        boot_artifact_sha256: "b".repeat(64),
        health: VmHealthBreakdown {
            helper: ComponentHealth::Stopped,
            transport: ComponentHealth::Stopped,
            keeper: ComponentHealth::Stopped,
            environment_fresh: true,
            services: ComponentHealth::Stopped,
        },
        last_stop: None,
    };
    save_vm_state(&ctrl.join("vm-state.json"), &state).unwrap();

    let meta = VmCliMetadata {
        schema: 1,
        sandbox_name: "eddemo".into(),
        project_root: fs::canonicalize(&proj).unwrap(),
        controller_dir: fs::canonicalize(&ctrl).unwrap(),
        instance_dir: fs::canonicalize(&inst).unwrap(),
        private_disk: inst.join("state.img"),
        helper_log: ctrl.join("helper.log"),
        ssh_identity_file: keys.client_private_key,
        ssh_known_hosts: keys.known_hosts,
        guest_boot_state: 1,
        manifest_path: h.root.join("unused/manifest.json"),
        vcpus: 2,
        memory_mib: 1024,
        egress_allow: Vec::new(),
        proxy_process: None,
        proxy_log: None,
        broker_sessions: Vec::new(),
        direct_env: BTreeMap::new(),
        disclosed_credentials: Vec::new(),
        workspace_disk: None,
        workload_image: None,
        shares: Vec::new(),
        provider_env: BTreeMap::new(),
        store_disk: None,
        environment: None,
        provenance: None,
        shell: None,
        trusted_manifest_sha256: None,
        protect: Vec::new(),
        hooks_pending: false,
        post_create_pending: false,
        listen: Default::default(),
        user: None,
    };
    fs::write(
        ctrl.join("vm-cli.json"),
        serde_json::to_vec_pretty(&meta).unwrap(),
    )
    .unwrap();

    // Options only native sandboxes answer are refused by name: dropping one
    // would answer a question that was not asked.
    write_project_manifest(&proj, "eddemo", "nix");
    for (args, option) in [
        (&["up", "--vm", "--plan"][..], "--plan"),
        (&["status", "--json"], "--json"),
        (&["status", "eddemo", "--wait"], "--wait"),
        (&["status", "eddemo", "--next"], "--next"),
        (&["logs", "eddemo", "--follow"], "--follow"),
        (&["logs", "eddemo", "--service", "api"], "--service"),
        (&["policy", "--diff"], "--diff"),
        (&["why", "--env", "PATH", "--recorded"], "--recorded"),
        (&["why", "--exec", "git"], "--exec"),
        (&["ssh-config", "--diff", "eddemo"], "--diff"),
    ] {
        let out = h.run_in(&proj, args, &[]);
        let said = stdout_and_stderr(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {said}");
        assert!(
            said.contains("config:") && said.contains(option) && said.contains("not supported"),
            "{args:?}: {said}"
        );
    }
    // The control: the same commands without the option still answer.
    let plain = h.run_in(&proj, &["status"], &[]);
    assert_eq!(
        plain.status.code(),
        Some(0),
        "{}",
        stdout_and_stderr(&plain)
    );
    fs::remove_file(proj.join("devcroft.toml")).unwrap();

    // An instance created before the project was shared is refused rather than
    // started with a working directory its guest does not have.
    write_project_manifest(&proj, "eddemo", "nix");
    let old_up = h.run_in(&proj, &["up", "--vm"], &[]);
    let old_err = String::from_utf8_lossy(&old_up.stderr);
    assert_eq!(old_up.status.code(), Some(2), "{old_err}");
    assert!(old_err.contains("private workspace disk"), "{old_err}");
    assert!(old_err.contains("runtime export-disk eddemo"), "{old_err}");
    assert!(old_err.contains("up --runtime vm --recreate"), "{old_err}");

    // Without trusted-editor grant: stdout is empty, stderr explains guest-served + grant hint.
    let omitted = h.run_in(&proj, &["ssh-config", "eddemo"], &[]);
    assert_eq!(omitted.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&omitted.stdout).is_empty());
    let omitted_err = String::from_utf8_lossy(&omitted.stderr);
    assert!(omitted_err.contains("guest-served"), "{omitted_err}");
    assert!(
        omitted_err.contains("grant trusted-editor"),
        "{omitted_err}"
    );

    let omitted_write = h.run_in(&proj, &["ssh-config", "--write", "eddemo"], &[]);
    assert_eq!(omitted_write.status.code(), Some(2));

    // After granting trusted-editor: stdout/write emits hardened Host eddemo.devcroft block.
    let grant = h.run_in(
        &proj,
        &[
            "runtime",
            "grant",
            "trusted-editor",
            "--project",
            proj.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(grant.status.code(), Some(0));

    let emitted = h.run_in(&proj, &["ssh-config", "eddemo"], &[]);
    assert_eq!(emitted.status.code(), Some(0));
    let block = String::from_utf8_lossy(&emitted.stdout);
    assert!(block.contains("Host eddemo.devcroft"), "{block}");
    assert!(block.contains("ForwardAgent no"), "{block}");
    assert!(block.contains("ForwardX11 no"), "{block}");
    assert!(block.contains("ClearAllForwardings yes"), "{block}");
    assert!(block.contains("StrictHostKeyChecking yes"), "{block}");

    let written = h.run_in(&proj, &["ssh-config", "--write", "eddemo"], &[]);
    assert_eq!(written.status.code(), Some(0));
    let ssh_cfg = fs::read_to_string(h.home.join(".ssh/config")).unwrap();
    assert!(ssh_cfg.contains("Host eddemo.devcroft"), "{ssh_cfg}");
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn real_libkrun_vm_cli_end_to_end_smoke() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let helper_src = repo_root.join("experiments/microvm/libkrun/target/debug/devcroft-krun-spike");
    let kernel_src = repo_root.join("experiments/microvm/artifacts/kernel-virtiofs/Image");
    let initramfs_src =
        repo_root.join("experiments/microvm/artifacts/stage-b-shares/initramfs.cpio");
    let runtime_src = repo_root.join("experiments/microvm/artifacts/stage-b-shares/runtime.img");
    if !helper_src.is_file()
        || !kernel_src.is_file()
        || !initramfs_src.is_file()
        || !runtime_src.is_file()
    {
        eprintln!("skipping real_libkrun_vm_cli_end_to_end_smoke: local microVM artifacts absent");
        return;
    }

    let mut h = TempHarness::new("e2e");
    h.sandbox_to_cleanup = Some("vmcliproj".into());

    // Build trusted bundle directory outside the project root.
    let bundle_root = h.root.join("trusted-bundle");
    let ver_dir = bundle_root.join("2026.11.1");
    fs::create_dir_all(&ver_dir).unwrap();
    std::os::unix::fs::symlink(&helper_src, ver_dir.join("devcroft-vm-helper")).unwrap();
    std::os::unix::fs::symlink(&kernel_src, ver_dir.join("Image")).unwrap();
    std::os::unix::fs::symlink(&initramfs_src, ver_dir.join("initramfs.cpio")).unwrap();
    std::os::unix::fs::symlink(&runtime_src, ver_dir.join("runtime.img")).unwrap();
    let prep_dummy = ver_dir.join("prep.img");
    let lic_dummy = ver_dir.join("LICENSES.txt");
    fs::write(&prep_dummy, b"prep-placeholder").unwrap();
    fs::write(&lic_dummy, b"Apache-2.0 GPL-2.0-only\n").unwrap();

    let mk_entry = |rel: &str, src: &Path| ArtifactEntry {
        relative_path: rel.into(),
        sha256: sha256_file_hex(src).unwrap(),
        size_bytes: fs::metadata(src).unwrap().len(),
        license_id: "Apache-2.0".into(),
        source_url: "https://releases.devcroft.invalid/local".into(),
    };
    let manifest = TrustedArtifactManifestV1 {
        schema: CONTRACT_SCHEMA_V1,
        manifest_version: "2026.11.1".into(),
        min_compatible_controller: "0.0.1".into(),
        max_compatible_controller: "9.9.9".into(),
        publisher_key_id: "local-dev".into(),
        signature_ed25519: "a".repeat(128),
        target: GuestTarget::LinuxArm64,
        artifacts: TrustedArtifactsV1 {
            helper: mk_entry("devcroft-vm-helper", &helper_src),
            kernel: mk_entry("Image", &kernel_src),
            initramfs: mk_entry("initramfs.cpio", &initramfs_src),
            runtime_image: mk_entry("runtime.img", &runtime_src),
            preparation_image: mk_entry("prep.img", &prep_dummy),
            license_inventory: mk_entry("LICENSES.txt", &lic_dummy),
            workload: None,
            data_seed: None,
            store_seed: None,
        },
    };
    let manifest_path = bundle_root.join("manifest.json");
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let proj = h.root.join("vmcliproj");
    write_project_manifest(&proj, "vmcliproj", "flox");

    // 1. Boot opt-in VM sandbox via `devcroft up --vm`.
    let up = h.run_in(
        &proj,
        &[
            "up",
            "--vm",
            "--vm-manifest",
            manifest_path.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(
        up.status.code(),
        Some(0),
        "up --vm failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&up.stdout),
        String::from_utf8_lossy(&up.stderr)
    );
    let up_out = String::from_utf8_lossy(&up.stdout);
    assert!(up_out.contains("vm (libkrun / linux-arm64)"), "{up_out}");

    // Wait-free subsequent `status` check.
    let status = h.run_in(&proj, &["status"], &[]);
    assert_eq!(status.status.code(), Some(0));
    let st_out = String::from_utf8_lossy(&status.stdout);
    assert!(
        st_out.contains("runtime: vm (libkrun / linux-arm64)"),
        "{st_out}"
    );
    assert!(st_out.contains("generation: 1"), "{st_out}");
    assert!(st_out.contains("helper: healthy"), "{st_out}");
    assert!(st_out.contains("transport: healthy"), "{st_out}");
    assert!(st_out.contains("keeper: healthy"), "{st_out}");

    // `ps` includes the live VM instance.
    let ps = h.run_in(&proj, &["ps"], &[]);
    assert_eq!(ps.status.code(), Some(0));
    let ps_out = String::from_utf8_lossy(&ps.stdout);
    assert!(ps_out.contains("vmcliproj\t[vm]\tvm healthy"), "{ps_out}");

    // Plain `devcroft up` (without `--vm`) refuses switching existing VM instance.
    let native_up = h.run_in(&proj, &["up"], &[]);
    assert_eq!(native_up.status.code(), Some(2));

    // `exec` runs inside Linux guest over vsock keeper and forwards exit codes verbatim.
    let exec_ok = h.run_in(
        &proj,
        &["exec", "--", "/bin/sh", "-c", "uname -s; echo hello-vm"],
        &[],
    );
    assert_eq!(
        exec_ok.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&exec_ok.stderr)
    );
    let exec_out = String::from_utf8_lossy(&exec_ok.stdout);
    assert!(exec_out.contains("Linux"), "{exec_out}");
    assert!(exec_out.contains("hello-vm"), "{exec_out}");

    let exec_nz = h.run_in(&proj, &["exec", "--", "/bin/sh", "-c", "exit 7"], &[]);
    assert_eq!(exec_nz.status.code(), Some(7));

    // `logs` exposes helper/guest log output.
    let logs = h.run_in(&proj, &["logs", "--tail", "20"], &[]);
    assert_eq!(logs.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&logs.stdout).trim().is_empty());

    // `down` performs orderly shutdown and preserves private disk.
    let down = h.run_in(&proj, &["down"], &[]);
    assert_eq!(
        down.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&down.stderr)
    );
    let down_out = String::from_utf8_lossy(&down.stdout);
    assert!(down_out.contains("orderly"), "{down_out}");
    assert!(down_out.contains("private disk retained"), "{down_out}");

    // Export retained private disk with SHA-256 verification.
    let exported = h.root.join("exported-state.img");
    let exp = h.run_in(
        &proj,
        &[
            "runtime",
            "export-disk",
            "vmcliproj",
            "--out",
            exported.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(
        exp.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&exp.stderr)
    );
    assert_eq!(fs::metadata(&exported).unwrap().len(), 1024 * 1024);

    // Cold restart increments generation while reusing private disk.
    let up2 = h.run_in(
        &proj,
        &[
            "up",
            "--vm",
            "--vm-manifest",
            manifest_path.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(
        up2.status.code(),
        Some(0),
        "cold restart failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&up2.stdout),
        String::from_utf8_lossy(&up2.stderr)
    );
    let st2 = h.run_in(&proj, &["status", "vmcliproj"], &[]);
    assert_eq!(st2.status.code(), Some(0));
    let st2_out = String::from_utf8_lossy(&st2.stdout);
    assert!(st2_out.contains("generation: 2"), "{st2_out}");

    let exec2 = h.run_in(
        &proj,
        &["exec", "--", "/bin/sh", "-c", "echo restarted"],
        &[],
    );
    assert_eq!(exec2.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&exec2.stdout).contains("restarted"));

    // Clean shutdown + `rm --yes` deletes all owned state.
    let rm = h.run_in(&proj, &["rm", "--yes"], &[]);
    assert_eq!(
        rm.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&rm.stderr)
    );
    assert!(!h.home.join(".local/share/devcroft/vmcliproj").exists());
    h.sandbox_to_cleanup = None;
}

#[test]
fn up_vm_refuses_unrestricted_network_default_allow() {
    let h = TempHarness::new("net-allow-refuse");
    let proj = h.root.join("vmopenproj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(
        proj.join("devcroft.toml"),
        "[sandbox]\nname = \"vmopenproj\"\n\n[env]\nprovider = \"flox\"\n\n[network]\ndefault = \"allow\"\n",
    )
    .unwrap();

    let out = h.run_in(&proj, &["up", "--vm"], &[]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("network.default = \"allow\""),
        "expected network.default refusal message, got: {stderr}"
    );
}

#[test]
fn real_libkrun_vm_egress_proxy_and_brokered_credentials_e2e() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let helper_src = repo_root.join("experiments/microvm/libkrun/target/debug/devcroft-krun-spike");
    let kernel_src = repo_root.join("experiments/microvm/artifacts/kernel-virtiofs/Image");
    let initramfs_src =
        repo_root.join("experiments/microvm/artifacts/stage-b-shares/initramfs.cpio");
    let runtime_src = repo_root.join("experiments/microvm/artifacts/stage-b-shares/runtime.img");
    if !helper_src.is_file()
        || !kernel_src.is_file()
        || !initramfs_src.is_file()
        || !runtime_src.is_file()
    {
        eprintln!(
            "skipping real_libkrun_vm_egress_proxy_and_brokered_credentials_e2e: local stage-b-egress-proxy artifacts absent"
        );
        return;
    }

    let mut h = TempHarness::new("egress-e2e");
    h.sandbox_to_cleanup = Some("vmegressproj".into());

    let bundle_root = h.root.join("trusted-bundle");
    let ver_dir = bundle_root.join("2026.11.1");
    fs::create_dir_all(&ver_dir).unwrap();
    std::os::unix::fs::symlink(&helper_src, ver_dir.join("devcroft-vm-helper")).unwrap();
    std::os::unix::fs::symlink(&kernel_src, ver_dir.join("Image")).unwrap();
    std::os::unix::fs::symlink(&initramfs_src, ver_dir.join("initramfs.cpio")).unwrap();
    std::os::unix::fs::symlink(&runtime_src, ver_dir.join("runtime.img")).unwrap();
    let prep_dummy = ver_dir.join("prep.img");
    let lic_dummy = ver_dir.join("LICENSES.txt");
    fs::write(&prep_dummy, b"prep-placeholder").unwrap();
    fs::write(&lic_dummy, b"Apache-2.0 GPL-2.0-only\n").unwrap();

    let mk_entry = |rel: &str, src: &Path| ArtifactEntry {
        relative_path: rel.into(),
        sha256: sha256_file_hex(src).unwrap(),
        size_bytes: fs::metadata(src).unwrap().len(),
        license_id: "Apache-2.0".into(),
        source_url: "https://releases.devcroft.invalid/local".into(),
    };
    let manifest = TrustedArtifactManifestV1 {
        schema: CONTRACT_SCHEMA_V1,
        manifest_version: "2026.11.1".into(),
        min_compatible_controller: "0.0.1".into(),
        max_compatible_controller: "9.9.9".into(),
        publisher_key_id: "local-dev".into(),
        signature_ed25519: "a".repeat(128),
        target: GuestTarget::LinuxArm64,
        artifacts: TrustedArtifactsV1 {
            helper: mk_entry("devcroft-vm-helper", &helper_src),
            kernel: mk_entry("Image", &kernel_src),
            initramfs: mk_entry("initramfs.cpio", &initramfs_src),
            runtime_image: mk_entry("runtime.img", &runtime_src),
            preparation_image: mk_entry("prep.img", &prep_dummy),
            license_inventory: mk_entry("LICENSES.txt", &lic_dummy),
            workload: None,
            data_seed: None,
            store_seed: None,
        },
    };
    let manifest_path = bundle_root.join("manifest.json");
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let proj = h.root.join("vmegressproj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(
        proj.join("devcroft.toml"),
        "[sandbox]\nname = \"vmegressproj\"\n\n[env]\nprovider = \"flox\"\n\n[env.vars]\nAPP_MODE = \"vm-e2e\"\n\n[network]\ndefault = \"deny\"\nallow = [\"api.openai.com\", \"api.anthropic.com\"]\n",
    )
    .unwrap();
    h.trust(&proj);
    h.grant(&proj);

    let real_secret = "sk-ant-real-host-secret-9999";
    let user_cfg_dir = h.xdg_config.join("devcroft");
    fs::create_dir_all(&user_cfg_dir).unwrap();
    fs::write(
        user_cfg_dir.join("config.toml"),
        "[[credentials.broker]]\nhost = \"api.anthropic.com\"\nheader = \"x-api-key\"\nenv = \"ANTHROPIC_API_KEY\"\nendpoint_env = \"ANTHROPIC_BASE_URL\"\nplaceholder = \"sk-ant-proxy-{}\"\n",
    )
    .unwrap();

    let up = h.run_in(
        &proj,
        &[
            "up",
            "--vm",
            "--vm-manifest",
            manifest_path.to_str().unwrap(),
        ],
        &[("ANTHROPIC_API_KEY", real_secret)],
    );
    assert_eq!(
        up.status.code(),
        Some(0),
        "up --vm failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&up.stdout),
        String::from_utf8_lossy(&up.stderr)
    );
    let up_out = String::from_utf8_lossy(&up.stdout);
    assert!(
        up_out.contains("egress-proxy: host relay active"),
        "{up_out}"
    );
    assert!(
        up_out.contains("broker: ANTHROPIC_API_KEY -> http://127.0.0.1:18080/broker0"),
        "{up_out}"
    );

    // `status` reports healthy egress-proxy and broker line.
    let status = h.run_in(&proj, &["status"], &[]);
    assert_eq!(status.status.code(), Some(0));
    let st_out = String::from_utf8_lossy(&status.stdout);
    assert!(st_out.contains("egress-proxy: healthy"), "{st_out}");
    assert!(
        st_out.contains("broker: ANTHROPIC_API_KEY -> http://127.0.0.1:18080/broker0"),
        "{st_out}"
    );

    // Zero-secret invariant: neither vm controller files nor guest env hold `real_secret`.
    let ctrl_root = h.home.join(".local/share/devcroft/vmegressproj");
    let cli_meta_json: serde_json::Value = serde_json::from_slice(
        &fs::read(ctrl_root.join("vm-ctrl/vm-cli.json")).expect("read vm-cli.json"),
    )
    .expect("parse vm-cli.json");
    let proxy_pid = cli_meta_json["proxy_process"]["pid"]
        .as_i64()
        .expect("proxy_process.pid") as libc::pid_t;
    for entry in fs::read_dir(ctrl_root.join("vm-ctrl")).unwrap() {
        let p = entry.unwrap().path();
        if p.is_file()
            && let Ok(bytes) = fs::read(&p)
        {
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(real_secret),
                "controller file {} leaked real broker secret!",
                p.display()
            );
        }
    }

    let env_probe = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "printf 'HTTPS_PROXY=%s\\nNO_PROXY=%s\\nAPP_MODE=%s\\nANTHROPIC_BASE_URL=%s\\nANTHROPIC_API_KEY=%s\\n' \"$HTTPS_PROXY\" \"$NO_PROXY\" \"$APP_MODE\" \"$ANTHROPIC_BASE_URL\" \"$ANTHROPIC_API_KEY\"",
        ],
        &[],
    );
    assert_eq!(
        env_probe.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&env_probe.stderr)
    );
    let env_out = String::from_utf8_lossy(&env_probe.stdout);
    assert!(
        env_out.contains("HTTPS_PROXY=http://127.0.0.1:18080"),
        "{env_out}"
    );
    assert!(
        env_out.contains("NO_PROXY=localhost,127.0.0.1,::1"),
        "{env_out}"
    );
    assert!(env_out.contains("APP_MODE=vm-e2e"), "{env_out}");
    assert!(
        env_out.contains("ANTHROPIC_BASE_URL=http://127.0.0.1:18080/broker0"),
        "{env_out}"
    );
    assert!(
        env_out.contains("ANTHROPIC_API_KEY=sk-ant-proxy-"),
        "{env_out}"
    );
    assert!(
        !env_out.contains(real_secret),
        "guest env leaked real secret: {env_out}"
    );

    // Denied host via proxy (`HTTP_PROXY=http://127.0.0.1:18080`) -> 403.
    let denied_host = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "/bin/busybox wget -Y on -T 5 -S -O - http://example.com/ 2>&1 || true",
        ],
        &[],
    );
    assert_eq!(
        denied_host.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&denied_host.stdout),
        String::from_utf8_lossy(&denied_host.stderr)
    );
    let denied_out = stdout_and_stderr(&denied_host);
    assert!(
        denied_out.contains("403"),
        "expected 403 for example.com, got: {denied_out}\nstderr: {}",
        String::from_utf8_lossy(&denied_host.stderr)
    );

    // Brokered request with wrong placeholder -> refused before reaching upstream.
    let wrong_broker = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "/bin/busybox wget -Y off -T 5 -S -O - --header=\"x-api-key: sk-ant-wrong\" \"$ANTHROPIC_BASE_URL/v1/models\" 2>&1 || true",
        ],
        &[],
    );
    assert_eq!(
        wrong_broker.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&wrong_broker.stdout),
        String::from_utf8_lossy(&wrong_broker.stderr)
    );
    let wrong_broker_out = stdout_and_stderr(&wrong_broker).to_ascii_lowercase();
    assert!(
        wrong_broker_out.contains("401") || wrong_broker_out.contains("403"),
        "expected 401/403 for wrong broker placeholder, got: {wrong_broker_out}"
    );
    assert!(
        !wrong_broker_out.contains("anthropic-") && !wrong_broker_out.contains("cf-ray"),
        "wrong placeholder unexpectedly reached upstream Anthropic API: {wrong_broker_out}"
    );

    // Brokered request with valid placeholder -> host proxy injects real host key
    // and completes live HTTPS call to https://api.anthropic.com/v1/models.
    let valid_broker = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "/bin/busybox wget -Y off -T 10 -S -O - --header=\"x-api-key: $ANTHROPIC_API_KEY\" \"$ANTHROPIC_BASE_URL/v1/models\" 2>&1 || true",
        ],
        &[],
    );
    assert_eq!(
        valid_broker.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&valid_broker.stdout),
        String::from_utf8_lossy(&valid_broker.stderr)
    );
    let valid_broker_raw = stdout_and_stderr(&valid_broker);
    let valid_broker_lower = valid_broker_raw.to_ascii_lowercase();
    assert!(
        !valid_broker_raw.contains(real_secret),
        "response leaked real host secret: {valid_broker_raw}"
    );
    assert!(
        !valid_broker_lower.contains("403"),
        "brokered request with valid placeholder was refused locally: {valid_broker_raw}"
    );
    assert!(
        valid_broker_lower.contains("http/1.1 401 unauthorized")
            || valid_broker_lower.contains("http/1.1 200"),
        "expected live upstream Anthropic HTTPS response (401 for synthetic key or 200), got: {valid_broker_raw}"
    );

    // Allowlisted non-brokered LLM host via proxy -> reaches api.openai.com.
    let allow_http = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "/bin/busybox wget -Y on -T 10 -S -O - http://api.openai.com/ 2>&1 || true",
        ],
        &[],
    );
    assert_eq!(
        allow_http.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&allow_http.stdout),
        String::from_utf8_lossy(&allow_http.stderr)
    );
    let allow_out = stdout_and_stderr(&allow_http);
    let allow_lower = allow_out.to_ascii_lowercase();
    assert!(
        allow_lower.contains("http/1.1") && !allow_lower.contains("devcroft: egress denied"),
        "expected live upstream HTTP response from api.openai.com, got: {allow_out}"
    );

    // Direct outbound bypass attempt fails (no guest NIC + Landlock blocks non-proxy ports).
    let direct_bypass = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "/bin/busybox wget -Y off -T 2 -O - http://1.1.1.1/",
        ],
        &[],
    );
    assert_ne!(
        direct_bypass.status.code(),
        Some(0),
        "direct bypass 1.1.1.1 unexpectedly succeeded!"
    );

    // `logs` surfaces both helper logs and host egress proxy logs without secrets.
    let logs = h.run_in(&proj, &["logs"], &[]);
    assert_eq!(logs.status.code(), Some(0));
    let logs_out = String::from_utf8_lossy(&logs.stdout);
    assert!(logs_out.contains("--- egress proxy ---"), "{logs_out}");
    assert!(logs_out.contains("example.com"), "{logs_out}");
    assert!(logs_out.contains("api.openai.com"), "{logs_out}");
    assert!(!logs_out.contains(real_secret), "logs leaked real secret!");

    // `down` stops both VM helper and host egress proxy cleanly.
    let down = h.run_in(&proj, &["down"], &[]);
    assert_eq!(
        down.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&down.stderr)
    );
    // Give the kernel a brief moment to reap the terminated proxy process if needed.
    std::thread::sleep(std::time::Duration::from_millis(100));
    let kill_rc = unsafe { libc::kill(proxy_pid, 0) };
    assert_eq!(
        kill_rc, -1,
        "egress proxy pid {proxy_pid} remained alive after down"
    );

    let rm = h.run_in(&proj, &["rm", "--yes"], &[]);
    assert_eq!(
        rm.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&rm.stderr)
    );
    assert!(!h.home.join(".local/share/devcroft/vmegressproj").exists());
    h.sandbox_to_cleanup = None;
}

#[test]
fn vm_policy_render_and_doctor_surface_vm_authority_without_secrets() {
    let h = TempHarness::new("vm-policy-doctor");
    let proj = h.root.join("vmpolproj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(
        proj.join("devcroft.toml"),
        "[sandbox]\nname = \"vmpolproj\"\n\n[env]\nprovider = \"flox\"\n\n[network]\ndefault = \"deny\"\nallow = [\"api.anthropic.com\"]\n",
    )
    .unwrap();
    h.trust(&proj);
    h.grant(&proj);

    let real_secret = "sk-ant-policy-secret-never-render";
    let user_cfg_dir = h.xdg_config.join("devcroft");
    fs::create_dir_all(&user_cfg_dir).unwrap();
    fs::write(
        user_cfg_dir.join("config.toml"),
        "[[credentials.broker]]\nhost = \"api.anthropic.com\"\nheader = \"x-api-key\"\nenv = \"ANTHROPIC_API_KEY\"\nendpoint_env = \"ANTHROPIC_BASE_URL\"\nplaceholder = \"sk-ant-proxy-{}\"\n",
    )
    .unwrap();

    let pol = h.run_in(
        &proj,
        &["policy", "--render", "--vm"],
        &[("ANTHROPIC_API_KEY", real_secret)],
    );
    assert_eq!(
        pol.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&pol.stderr)
    );
    let pol_out = String::from_utf8_lossy(&pol.stdout);
    assert!(pol_out.contains("vm-plan:"), "{pol_out}");
    assert!(pol_out.contains("nic=false tsi=false"), "{pol_out}");
    assert!(pol_out.contains("api.anthropic.com"), "{pol_out}");
    assert!(
        pol_out.contains("broker: ANTHROPIC_API_KEY -> http://127.0.0.1:18080/broker0"),
        "{pol_out}"
    );
    assert!(
        !pol_out.contains(real_secret),
        "policy render leaked real host secret: {pol_out}"
    );

    // Refuses network.default = "allow" in VM mode.
    fs::write(
        proj.join("devcroft.toml"),
        "[sandbox]\nname = \"vmpolproj\"\n\n[env]\nprovider = \"flox\"\n\n[network]\ndefault = \"allow\"\n",
    )
    .unwrap();
    let bad_pol = h.run_in(&proj, &["policy", "--render", "--vm"], &[]);
    assert_eq!(bad_pol.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_pol.stderr).contains("network.default = \"allow\""));

    // `doctor` surfaces opt-in VM qualification and artifact status without failing.
    let doc = h.run_in(&proj, &["doctor"], &[]);
    let doc_out = String::from_utf8_lossy(&doc.stdout);
    assert!(doc_out.contains("[INFO] vm-runtime:"), "{doc_out}");
    assert!(doc_out.contains("[INFO] vm-artifacts:"), "{doc_out}");
}

#[test]
fn real_libkrun_vm_install_local_sync_and_ssh_e2e() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let helper_src = repo_root.join("experiments/microvm/libkrun/target/debug/devcroft-krun-spike");
    let kernel_src = repo_root.join("experiments/microvm/artifacts/kernel-virtiofs/Image");
    let initramfs_src =
        repo_root.join("experiments/microvm/artifacts/stage-b-shares/initramfs.cpio");
    let runtime_src = repo_root.join("experiments/microvm/artifacts/stage-b-shares/runtime.img");
    if !helper_src.is_file()
        || !kernel_src.is_file()
        || !initramfs_src.is_file()
        || !runtime_src.is_file()
    {
        eprintln!(
            "skipping real_libkrun_vm_install_local_sync_and_ssh_e2e: local stage-b-egress-proxy artifacts absent"
        );
        return;
    }

    let mut h = TempHarness::new("sync-ssh-e2e");
    h.sandbox_to_cleanup = Some("vmsyncproj".into());

    let proj = h.root.join("vmsyncproj");
    write_project_manifest(&proj, "vmsyncproj", "flox");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(proj.join("src/hello.txt"), b"hello-from-host\n").unwrap();
    fs::create_dir_all(proj.join(".git")).unwrap();
    fs::write(proj.join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();
    let proj = fs::canonicalize(&proj).unwrap();

    // 1. Install local bundle into default user store (`~/.local/share/devcroft/vm-artifacts`).
    let inst = h.run_in(
        &proj,
        &[
            "runtime",
            "bundle",
            "install",
            "--helper",
            helper_src.to_str().unwrap(),
            "--kernel",
            kernel_src.to_str().unwrap(),
            "--initramfs",
            initramfs_src.to_str().unwrap(),
            "--runtime",
            runtime_src.to_str().unwrap(),
            "--version",
            "local-e2e-1",
        ],
        &[],
    );
    assert_eq!(
        inst.status.code(),
        Some(0),
        "bundle install failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&inst.stdout),
        String::from_utf8_lossy(&inst.stderr)
    );

    let rstat = h.run_in(&proj, &["runtime", "status"], &[]);
    assert_eq!(rstat.status.code(), Some(0));
    let rstat_out = String::from_utf8_lossy(&rstat.stdout);
    assert!(
        rstat_out.contains("vm-artifacts: installed (local-e2e-1,"),
        "{rstat_out}"
    );

    // 2. Boot opt-in VM WITHOUT `--vm-manifest`; the project is shared, not copied.
    let up = h.run_in(&proj, &["up", "--vm"], &[]);
    assert_eq!(
        up.status.code(),
        Some(0),
        "up --vm failed without --vm-manifest\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&up.stdout),
        String::from_utf8_lossy(&up.stderr)
    );

    // 3. The project's files, `.git` included, are there without a transfer.
    let check_sync = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "cat src/hello.txt; test -e .git/HEAD; echo SYNC_OK",
        ],
        &[],
    );
    assert_eq!(
        check_sync.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&check_sync.stderr)
    );
    let check_out = String::from_utf8_lossy(&check_sync.stdout);
    assert!(check_out.contains("hello-from-host"), "{check_out}");
    assert!(check_out.contains("SYNC_OK"), "{check_out}");

    // 4. Real OpenSSH exec over per-instance keys + `devcroft proxy --no-up` -> vsock 1026.
    let ssh_exec = h.run_in(
        &proj,
        &[
            "ssh",
            "vmsyncproj",
            "--",
            "sh",
            "-c",
            &format!("uname -s; cat {}/src/hello.txt", proj.display()),
        ],
        &[],
    );
    assert_eq!(
        ssh_exec.status.code(),
        Some(0),
        "devcroft ssh failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&ssh_exec.stdout),
        String::from_utf8_lossy(&ssh_exec.stderr)
    );
    let ssh_out = String::from_utf8_lossy(&ssh_exec.stdout);
    assert!(ssh_out.contains("Linux"), "{ssh_out}");
    assert!(ssh_out.contains("hello-from-host"), "{ssh_out}");

    // 5. Real SSH local port-forward (`-N -L`) to the guest's allowed loopback service (:8080).
    let free_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let forward_spec = format!("127.0.0.1:{free_port}:127.0.0.1:8080");
    let mut tunnel = Command::new(devcroft_bin())
        .args(["ssh", "-N", "-L", &forward_spec, "vmsyncproj"])
        .current_dir(&proj)
        .env("HOME", &h.home)
        .env("XDG_CONFIG_HOME", &h.xdg_config)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn devcroft ssh -N -L tunnel");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut response = String::new();
    while Instant::now() < deadline {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", free_port)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ =
                stream.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut buf = Vec::new();
            let _ = stream.read_to_end(&mut buf);
            let text = String::from_utf8_lossy(&buf).into_owned();
            if !text.is_empty() {
                response = text;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = tunnel.kill();
    let _ = tunnel.wait();
    assert!(
        response.contains("200 OK") && response.contains("instance="),
        "expected forwarded HTTP fixture response from guest :8080, got: {response}"
    );

    // 6. A guest edit is a host edit, as from a native sandbox.
    let mutate = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "printf 'edited-by-agent\\n' > src/from_guest.txt",
        ],
        &[],
    );
    assert_eq!(mutate.status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(proj.join("src/from_guest.txt")).unwrap(),
        "edited-by-agent\n"
    );

    let rm = h.run_in(&proj, &["rm", "--yes"], &[]);
    assert_eq!(rm.status.code(), Some(0));
    assert!(!h.home.join(".local/share/devcroft/vmsyncproj").exists());
    h.sandbox_to_cleanup = None;
}

#[test]
fn vm_why_explains_egress_broker_env_and_no_host_mounts() {
    let h = TempHarness::new("vm-why");
    let proj = h.root.join("vmwhyproj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(
        proj.join("devcroft.toml"),
        "[sandbox]\nname = \"vmwhyproj\"\n\n[env]\nprovider = \"flox\"\n\n[env.vars]\nPUBLIC_VAR = \"dev\"\n\n[network]\ndefault = \"deny\"\nallow = [\"api.anthropic.com\"]\n",
    )
    .unwrap();
    h.trust(&proj);
    h.grant(&proj);

    let real_secret = "sk-ant-why-secret-value";
    let user_cfg_dir = h.xdg_config.join("devcroft");
    fs::create_dir_all(&user_cfg_dir).unwrap();
    fs::write(
        user_cfg_dir.join("config.toml"),
        "[[credentials.broker]]\nhost = \"api.anthropic.com\"\nheader = \"x-api-key\"\nenv = \"ANTHROPIC_API_KEY\"\nendpoint_env = \"ANTHROPIC_BASE_URL\"\n",
    )
    .unwrap();

    let allowed_host = h.run_in(
        &proj,
        &["why", "--vm", "--host", "api.anthropic.com"],
        &[("ANTHROPIC_API_KEY", real_secret)],
    );
    assert_eq!(allowed_host.status.code(), Some(0));
    let allowed_out = String::from_utf8_lossy(&allowed_host.stdout);
    assert!(allowed_out.contains("ALLOWED"), "{allowed_out}");
    assert!(allowed_out.contains("broker0"), "{allowed_out}");

    let denied_host = h.run_in(&proj, &["why", "--vm", "--host", "example.com"], &[]);
    assert_eq!(denied_host.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&denied_host.stdout).contains("DENIED"));

    let private_host = h.run_in(&proj, &["why", "--vm", "--host", "127.0.0.1"], &[]);
    assert_eq!(private_host.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&private_host.stdout).contains("DENIED"));

    let env_broker = h.run_in(
        &proj,
        &["why", "--vm", "--env", "ANTHROPIC_API_KEY"],
        &[("ANTHROPIC_API_KEY", real_secret)],
    );
    assert_eq!(env_broker.status.code(), Some(0));
    let env_out = String::from_utf8_lossy(&env_broker.stdout);
    assert!(env_out.contains("ALLOWED"), "{env_out}");
    assert!(env_out.contains("placeholder"), "{env_out}");
    assert!(!env_out.contains(real_secret), "leaked secret: {env_out}");

    let env_denied = h.run_in(&proj, &["why", "--vm", "--env", "UNDECLARED_SECRET"], &[]);
    assert_eq!(env_denied.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&env_denied.stdout).contains("DENIED"));

    let path_denied = h.run_in(
        &proj,
        &[
            "why",
            "--vm",
            "--path",
            "/etc/ssh/sshd_config",
            "--op",
            "read",
        ],
        &[],
    );
    assert_eq!(path_denied.status.code(), Some(0));
    let path_out = String::from_utf8_lossy(&path_denied.stdout);
    assert!(path_out.contains("DENIED"), "{path_out}");
    assert!(path_out.contains("virtio-fs"), "{path_out}");
}

#[test]
fn real_libkrun_vm_workload_toolchain_and_persistent_workspace_e2e() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let helper_src = repo_root.join("experiments/microvm/libkrun/target/debug/devcroft-krun-spike");
    let kernel_src = repo_root.join("experiments/microvm/artifacts/kernel-virtiofs/Image");
    let initramfs_src =
        repo_root.join("experiments/microvm/artifacts/stage-b-workload-shares/initramfs.cpio");
    let runtime_src =
        repo_root.join("experiments/microvm/artifacts/stage-b-workload-shares/runtime.img");
    let workload_src = repo_root.join("experiments/microvm/artifacts/workload/toolchain.img");
    let data_seed_src = repo_root.join("experiments/microvm/artifacts/workload/data.seed.img");
    if !helper_src.is_file()
        || !kernel_src.is_file()
        || !initramfs_src.is_file()
        || !runtime_src.is_file()
        || !workload_src.is_file()
        || !data_seed_src.is_file()
    {
        eprintln!(
            "skipping real_libkrun_vm_workload_toolchain_and_persistent_workspace_e2e: workload artifacts absent"
        );
        return;
    }

    let mut h = TempHarness::new("workload-e2e");
    h.sandbox_to_cleanup = Some("vmworkproj".into());

    let proj = h.root.join("vmworkproj");
    write_project_manifest(&proj, "vmworkproj", "flox");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(
        proj.join("src/hello.c"),
        b"#include <stdio.h>\nint main(void) { puts(\"hello-from-vm-gcc\"); return 0; }\n",
    )
    .unwrap();

    // 1. Install workload-enabled bundle (`toolchain.img` + `data.seed.img`).
    let inst = h.run_in(
        &proj,
        &[
            "runtime",
            "bundle",
            "install",
            "--helper",
            helper_src.to_str().unwrap(),
            "--kernel",
            kernel_src.to_str().unwrap(),
            "--initramfs",
            initramfs_src.to_str().unwrap(),
            "--runtime",
            runtime_src.to_str().unwrap(),
            "--workload",
            workload_src.to_str().unwrap(),
            "--data-seed",
            data_seed_src.to_str().unwrap(),
            "--version",
            "workload-e2e-1",
        ],
        &[],
    );
    assert_eq!(
        inst.status.code(),
        Some(0),
        "bundle install +workload failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&inst.stdout),
        String::from_utf8_lossy(&inst.stderr)
    );
    assert!(
        String::from_utf8_lossy(&inst.stdout).contains("+workload"),
        "{}",
        String::from_utf8_lossy(&inst.stdout)
    );

    // 2. Boot the VM; the project is shared into it.
    let up = h.run_in(&proj, &["up", "--vm"], &[]);
    assert_eq!(
        up.status.code(),
        Some(0),
        "up --vm failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&up.stdout),
        String::from_utf8_lossy(&up.stderr)
    );

    let st = h.run_in(&proj, &["status", "vmworkproj"], &[]);
    assert_eq!(st.status.code(), Some(0));
    let st_out = String::from_utf8_lossy(&st.stdout);
    assert!(!st_out.contains("workspace-disk:"), "{st_out}");
    assert!(st_out.contains("workload-image:"), "{st_out}");

    // 3. Compile and execute C code inside the Landlock-confined guest using mounted `/toolchain` gcc.
    let build_and_run = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "PATH=/usr/bin:/bin /usr/bin/gcc -O2 src/hello.c -o hello_bin && ./hello_bin",
        ],
        &[],
    );
    assert_eq!(
        build_and_run.status.code(),
        Some(0),
        "gcc compile/run failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build_and_run.stdout),
        String::from_utf8_lossy(&build_and_run.stderr)
    );
    assert!(
        String::from_utf8_lossy(&build_and_run.stdout).contains("hello-from-vm-gcc"),
        "{}",
        String::from_utf8_lossy(&build_and_run.stdout)
    );

    // The build output is a host file, as from a native sandbox.
    assert!(proj.join("hello_bin").is_file());

    // 4. Cold shutdown & restart: the build output is still there.
    let down = h.run_in(&proj, &["down", "vmworkproj"], &[]);
    assert_eq!(down.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&down.stdout).contains("orderly"),
        "down: {}\n{}\nhelper log: {}",
        String::from_utf8_lossy(&down.stdout),
        String::from_utf8_lossy(&down.stderr),
        fs::read_to_string(
            h.home
                .join(".local/share/devcroft/vmworkproj/vm/helper.log")
        )
        .unwrap_or_default()
    );

    let up2 = h.run_in(&proj, &["up", "--vm"], &[]);
    assert_eq!(
        up2.status.code(),
        Some(0),
        "cold restart failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&up2.stdout),
        String::from_utf8_lossy(&up2.stderr)
    );
    let st2 = h.run_in(&proj, &["status", "vmworkproj"], &[]);
    assert_eq!(st2.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&st2.stdout).contains("generation: 2"));

    let rerun = h.run_in(&proj, &["exec", "--", "./hello_bin"], &[]);
    assert_eq!(
        rerun.status.code(),
        Some(0),
        "persisted binary run failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&rerun.stdout),
        String::from_utf8_lossy(&rerun.stderr)
    );
    assert!(
        String::from_utf8_lossy(&rerun.stdout).contains("hello-from-vm-gcc"),
        "{}",
        String::from_utf8_lossy(&rerun.stdout)
    );

    let rm = h.run_in(&proj, &["rm", "--yes"], &[]);
    assert_eq!(rm.status.code(), Some(0));
    assert!(!h.home.join(".local/share/devcroft/vmworkproj").exists());
    h.sandbox_to_cleanup = None;
}

#[test]
fn real_libkrun_vm_coding_agents_tls_and_broker_e2e() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let helper_src = repo_root.join("experiments/microvm/libkrun/target/debug/devcroft-krun-spike");
    let kernel_src = repo_root.join("experiments/microvm/artifacts/kernel-virtiofs/Image");
    let initramfs_src =
        repo_root.join("experiments/microvm/artifacts/stage-b-nix-shares/initramfs.cpio");
    let runtime_src =
        repo_root.join("experiments/microvm/artifacts/stage-b-nix-shares/runtime.img");
    let workload_src = repo_root.join("experiments/microvm/artifacts/agents/toolchain.img");
    let data_seed_src = repo_root.join("experiments/microvm/artifacts/agents/data.seed.img");
    if !helper_src.is_file()
        || !kernel_src.is_file()
        || !initramfs_src.is_file()
        || !runtime_src.is_file()
        || !workload_src.is_file()
        || !data_seed_src.is_file()
    {
        eprintln!(
            "skipping real_libkrun_vm_coding_agents_tls_and_broker_e2e: Nix agents artifacts absent"
        );
        return;
    }

    let mut h = TempHarness::new("agents-e2e");
    h.sandbox_to_cleanup = Some("vmagentproj".into());

    let proj = h.root.join("vmagentproj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(
        proj.join("devcroft.toml"),
        "[sandbox]\nname = \"vmagentproj\"\n\n[env]\nprovider = \"flox\"\n\n[env.vars]\nCLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC = \"1\"\nCLAUDE_CODE_MAX_RETRIES = \"0\"\n\n[network]\ndefault = \"deny\"\nallow = [\"api.anthropic.com\", \"api.openai.com\"]\n",
    )
    .unwrap();
    h.trust(&proj);
    h.grant(&proj);

    let real_secret = "sk-ant-real-host-agent-secret-4242";
    let user_cfg_dir = h.xdg_config.join("devcroft");
    fs::create_dir_all(&user_cfg_dir).unwrap();
    fs::write(
        user_cfg_dir.join("config.toml"),
        "[[credentials.broker]]\nhost = \"api.anthropic.com\"\nheader = \"x-api-key\"\nenv = \"ANTHROPIC_API_KEY\"\nendpoint_env = \"ANTHROPIC_BASE_URL\"\nplaceholder = \"sk-ant-proxy-{}\"\n",
    )
    .unwrap();

    // 1. Install Nix coding-agent bundle (`claude`, `codex`, `curl`, `ca-bundle.crt`).
    let inst = h.run_in(
        &proj,
        &[
            "runtime",
            "bundle",
            "install",
            "--helper",
            helper_src.to_str().unwrap(),
            "--kernel",
            kernel_src.to_str().unwrap(),
            "--initramfs",
            initramfs_src.to_str().unwrap(),
            "--runtime",
            runtime_src.to_str().unwrap(),
            "--workload",
            workload_src.to_str().unwrap(),
            "--data-seed",
            data_seed_src.to_str().unwrap(),
            "--version",
            "agents-e2e-1",
        ],
        &[],
    );
    assert_eq!(
        inst.status.code(),
        Some(0),
        "bundle install agents failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&inst.stdout),
        String::from_utf8_lossy(&inst.stderr)
    );

    // 2. Boot VM with host `nono-proxy` + zero-secret broker for Anthropic.
    let up = h.run_in(
        &proj,
        &["up", "--vm"],
        &[("ANTHROPIC_API_KEY", real_secret)],
    );
    assert_eq!(
        up.status.code(),
        Some(0),
        "up --vm agents failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&up.stdout),
        String::from_utf8_lossy(&up.stderr)
    );

    // 3. Verify guest env (`SSL_CERT_FILE`, `HTTPS_PROXY`, broker placeholder without real secret).
    let env_probe = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "printf 'SSL_CERT_FILE=%s\\nHTTPS_PROXY=%s\\nANTHROPIC_BASE_URL=%s\\nANTHROPIC_API_KEY=%s\\n' \"$SSL_CERT_FILE\" \"$HTTPS_PROXY\" \"$ANTHROPIC_BASE_URL\" \"$ANTHROPIC_API_KEY\"",
        ],
        &[],
    );
    assert_eq!(env_probe.status.code(), Some(0));
    let env_out = String::from_utf8_lossy(&env_probe.stdout);
    assert!(
        env_out.contains("SSL_CERT_FILE=/usr/etc/ssl/certs/ca-bundle.crt"),
        "{env_out}"
    );
    assert!(
        env_out.contains("HTTPS_PROXY=http://127.0.0.1:18080"),
        "{env_out}"
    );
    assert!(
        env_out.contains("ANTHROPIC_BASE_URL=http://127.0.0.1:18080/broker0"),
        "{env_out}"
    );
    assert!(
        env_out.contains("ANTHROPIC_API_KEY=sk-ant-proxy-"),
        "{env_out}"
    );
    assert!(
        !env_out.contains(real_secret),
        "real secret leaked into guest env: {env_out}"
    );

    // 4. Real end-to-end TLS over HTTPS_PROXY via `curl`:
    //    - allowlisted `https://api.openai.com/v1/models` succeeds TLS handshake -> live HTTP 401
    //    - denied `https://example.com/` refused 403 by proxy
    //    - direct bypass `https://1.1.1.1/` refused by Landlock + no guest NIC
    let tls_allow = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "curl -sS -o /dev/null -w '%{http_code}' --max-time 15 https://api.openai.com/v1/models",
        ],
        &[],
    );
    assert_eq!(
        tls_allow.status.code(),
        Some(0),
        "curl https://api.openai.com failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&tls_allow.stdout),
        String::from_utf8_lossy(&tls_allow.stderr)
    );
    let tls_code = String::from_utf8_lossy(&tls_allow.stdout);
    assert!(
        tls_code.trim() == "401" || tls_code.trim() == "200",
        "expected live OpenAI HTTPS 401/200, got: {tls_code}"
    );

    let tls_deny = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "curl -sS -i --max-time 10 https://example.com/ 2>&1 || true",
        ],
        &[],
    );
    let tls_deny_out = String::from_utf8_lossy(&tls_deny.stdout);
    assert!(
        tls_deny_out.contains("403"),
        "expected proxy 403 for https://example.com/, got: {tls_deny_out}"
    );

    let tls_bypass = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "curl --noproxy '*' --max-time 3 https://1.1.1.1/",
        ],
        &[],
    );
    assert_ne!(
        tls_bypass.status.code(),
        Some(0),
        "direct HTTPS bypass unexpectedly succeeded"
    );

    // 5. Real Claude Code (`claude --bare -p`) inside the Landlock-confined VM talking to
    //    live `https://api.anthropic.com` via `/broker0` with zero host API key in the guest.
    let claude_run = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "claude --bare -p --output-format stream-json --verbose --no-session-persistence --tools '' --model claude-sonnet-4-5 'Reply only ok.' 2>&1 || true",
        ],
        &[],
    );
    assert_eq!(claude_run.status.code(), Some(0));
    let claude_out = String::from_utf8_lossy(&claude_run.stdout);
    assert!(
        !claude_out.contains(real_secret),
        "claude output leaked real host secret: {claude_out}"
    );
    let claude_lower = claude_out.to_ascii_lowercase();
    assert!(
        claude_lower.contains("\"subtype\":\"init\"")
            || claude_lower.contains("authentication_error")
            || claude_lower.contains("invalid x-api-key")
            || claude_lower.contains("401"),
        "expected Claude Code init + live Anthropic response via broker0, got:\n{claude_out}"
    );

    // 6. Real Codex binary starts cleanly inside the Landlock-confined VM.
    let codex_ver = h.run_in(&proj, &["exec", "--", "/usr/bin/codex", "--version"], &[]);
    assert_eq!(
        codex_ver.status.code(),
        Some(0),
        "codex --version failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&codex_ver.stdout),
        String::from_utf8_lossy(&codex_ver.stderr)
    );
    assert!(
        String::from_utf8_lossy(&codex_ver.stdout).contains("codex"),
        "{}",
        String::from_utf8_lossy(&codex_ver.stdout)
    );

    // Logs must never leak the real host secret.
    let logs = h.run_in(&proj, &["logs"], &[]);
    assert_eq!(logs.status.code(), Some(0));
    assert!(
        !String::from_utf8_lossy(&logs.stdout).contains(real_secret),
        "logs leaked real host secret!"
    );

    let rm = h.run_in(&proj, &["rm", "--yes"], &[]);
    assert_eq!(rm.status.code(), Some(0));
    assert!(!h.home.join(".local/share/devcroft/vmagentproj").exists());
    h.sandbox_to_cleanup = None;
}

/// VM mode installs no agent package, so an agent flag is refused by name
/// instead of being accepted and dropped.
#[test]
fn up_vm_refuses_agent_flags() {
    let h = TempHarness::new("agentflags");
    let proj = h.root.join("vmagent");
    write_project_manifest(&proj, "vmagent", "nix");
    for flags in [&["--agent", "codex"][..], &["--no-agent"][..]] {
        let args: Vec<&str> = ["up", "--vm"].iter().chain(flags).copied().collect();
        let up = h.run_in(&proj, &args, &[]);
        let stderr = String::from_utf8_lossy(&up.stderr);
        assert_eq!(up.status.code(), Some(2), "{flags:?}: {stderr}");
        assert!(stderr.contains("not supported in VM mode"), "{stderr}");
    }
}

/// A tooling layer isn't composed in VM mode, so it's refused by name whether
/// the flag or the user configuration asks for it, and starts nothing.
#[test]
fn up_vm_refuses_a_tooling_layer() {
    let h = TempHarness::new("toolslayer");
    let proj = h.root.join("vmtools");
    write_project_manifest(&proj, "vmtools", "nix");
    let refused = |args: &[&str], source: &str| {
        let up = h.run_in(&proj, args, &[]);
        let said = stdout_and_stderr(&up);
        assert_eq!(up.status.code(), Some(2), "{args:?}: {said}");
        assert!(
            said.contains(&format!("{source} ")) && said.contains("not supported in VM mode"),
            "{args:?}: {said}"
        );
        let state = h.home.join(".local/share/devcroft/vmtools");
        assert!(!state.exists(), "{args:?} left {}", state.display());
    };
    refused(&["up", "--vm", "--tools", "/"], "--tools");
    let config = h.xdg_config.join("devcroft/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "[tools]\npath = \"~/tools\"\n").unwrap();
    refused(&["up", "--vm"], "[tools] in your user configuration");
}

/// `align-vm-runtime-with-native` 4.9: every provider native `up` accepts is
/// either prepared for the guest or refused by name; none gets the bundle's
/// toolchain or native state. Each one that is prepared starts in its own
/// `real_libkrun_vm_*` test; here none has a definition to prepare.
#[test]
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn up_vm_names_every_provider_it_cannot_start() {
    let h = TempHarness::new("everyprovider");
    for provider in ["nix", "flox", "devbox", "devenv", "mise", "pixi", "swift"] {
        let name = format!("every{provider}");
        let proj = h.root.join(&name);
        write_project_manifest(&proj, &name, provider);
        let out = h.run_in(
            &proj,
            &["up", "--vm"],
            &[("DEVCROFT_TEST_VM_BUNDLE_TOOLCHAIN", "0")],
        );
        let said = stdout_and_stderr(&out);
        let standard_swift = provider == "swift" && !cfg!(feature = "research-swift-provider");
        let code = if standard_swift { 2 } else { 3 };
        assert_eq!(out.status.code(), Some(code), "{provider}: {said}");
        assert!(said.contains(provider), "{provider}: {said}");
        let state = h.home.join(".local/share/devcroft").join(&name);
        assert!(
            !state.join("meta.json").exists(),
            "{provider}: native state"
        );
    }
}

#[test]
fn up_vm_refuses_ungranted_egress_and_forward_and_why_explains() {
    let h = TempHarness::new("ungranted");
    let proj = h.root.join("vmungranted");
    fs::create_dir_all(&proj).unwrap();
    fs::write(
        proj.join("devcroft.toml"),
        "[sandbox]\nname = \"vmungranted\"\n\n[env]\nprovider = \"nix\"\nforward = [\"AWS_SECRET_ACCESS_KEY\"]\n\n[network]\ndefault = \"deny\"\nallow = [\"api.example.com\"]\n",
    )
    .unwrap();
    let up = h.run_in(
        &proj,
        &["up", "--vm"],
        &[("AWS_SECRET_ACCESS_KEY", "s3cr3t")],
    );
    let stderr = String::from_utf8_lossy(&up.stderr);
    assert_eq!(up.status.code(), Some(2), "stderr: {stderr}");
    assert!(stderr.contains("api.example.com"), "{stderr}");
    assert!(stderr.contains("AWS_SECRET_ACCESS_KEY"), "{stderr}");
    assert!(stderr.contains("devcroft runtime grant"), "{stderr}");
    assert!(!stderr.contains("s3cr3t"));

    let why = h.run_in(&proj, &["why", "--vm", "--host", "api.example.com"], &[]);
    let out = String::from_utf8_lossy(&why.stdout);
    assert!(out.starts_with("DENIED"), "{out}");
    assert!(out.contains("not granted"), "{out}");

    let render = h.run_in(&proj, &["policy", "--render", "--vm"], &[]);
    let plan = String::from_utf8_lossy(&render.stdout);
    assert!(
        plan.contains("api.example.com (origin: project:request, not granted; refused)"),
        "{plan}"
    );
    assert!(!plan.contains("origin: user:grant"), "{plan}");
}

/// Boot a trusted bundle from `kernel` and `guest_dir` and return the manifest
/// path; `None` when the local artifacts are absent.
fn local_bundle(h: &TempHarness, kernel: &str, guest_dir: &str) -> Option<PathBuf> {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let helper_src = repo_root.join("experiments/microvm/libkrun/target/debug/devcroft-krun-spike");
    let kernel_src = repo_root.join(format!("experiments/microvm/artifacts/{kernel}/Image"));
    let initramfs_src = repo_root.join(format!(
        "experiments/microvm/artifacts/{guest_dir}/initramfs.cpio"
    ));
    let runtime_src = repo_root.join(format!(
        "experiments/microvm/artifacts/{guest_dir}/runtime.img"
    ));
    if ![&helper_src, &kernel_src, &initramfs_src, &runtime_src]
        .iter()
        .all(|p| p.is_file())
    {
        return None;
    }
    let bundle_root = h.root.join("trusted-bundle");
    let ver_dir = bundle_root.join("2026.11.1");
    fs::create_dir_all(&ver_dir).unwrap();
    std::os::unix::fs::symlink(&helper_src, ver_dir.join("devcroft-vm-helper")).unwrap();
    std::os::unix::fs::symlink(&kernel_src, ver_dir.join("Image")).unwrap();
    std::os::unix::fs::symlink(&initramfs_src, ver_dir.join("initramfs.cpio")).unwrap();
    std::os::unix::fs::symlink(&runtime_src, ver_dir.join("runtime.img")).unwrap();
    let prep_dummy = ver_dir.join("prep.img");
    let lic_dummy = ver_dir.join("LICENSES.txt");
    fs::write(&prep_dummy, b"prep-placeholder").unwrap();
    fs::write(&lic_dummy, b"Apache-2.0 GPL-2.0-only\n").unwrap();
    let mk_entry = |rel: &str, src: &Path| ArtifactEntry {
        relative_path: rel.into(),
        sha256: sha256_file_hex(src).unwrap(),
        size_bytes: fs::metadata(src).unwrap().len(),
        license_id: "Apache-2.0".into(),
        source_url: "https://releases.devcroft.invalid/local".into(),
    };
    let manifest = TrustedArtifactManifestV1 {
        schema: CONTRACT_SCHEMA_V1,
        manifest_version: "2026.11.1".into(),
        min_compatible_controller: "0.0.1".into(),
        max_compatible_controller: "9.9.9".into(),
        publisher_key_id: "local-dev".into(),
        signature_ed25519: "a".repeat(128),
        target: GuestTarget::LinuxArm64,
        artifacts: TrustedArtifactsV1 {
            helper: mk_entry("devcroft-vm-helper", &helper_src),
            kernel: mk_entry("Image", &kernel_src),
            initramfs: mk_entry("initramfs.cpio", &initramfs_src),
            runtime_image: mk_entry("runtime.img", &runtime_src),
            preparation_image: mk_entry("prep.img", &prep_dummy),
            license_inventory: mk_entry("LICENSES.txt", &lic_dummy),
            workload: None,
            data_seed: None,
            store_seed: None,
        },
    };
    let manifest_path = bundle_root.join("manifest.json");
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    Some(manifest_path)
}

/// Both streams of a guest command. The runtime's `sh` (brush) does not apply
/// `2>&1` to external commands (`docs/known-gaps.md`), so a check must not rely
/// on it to find what `wget -S` prints on stderr.
fn stdout_and_stderr(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn exec_sh(h: &TempHarness, cwd: &Path, script: &str) -> (i32, String, String) {
    let out = h.run_in(cwd, &["exec", "--", "/bin/sh", "-c", script], &[]);
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A VM whose record can't be read is an error in every command, never a native
/// sandbox of the same name.
#[test]
fn an_unreadable_vm_record_is_never_taken_for_a_native_sandbox() {
    let h = TempHarness::new("vmrecord");
    let proj = h.root.join("vmrecord");
    write_project_manifest(&proj, "vmrecord", "nix");
    let ctrl = h.home.join(".local/share/devcroft/vmrecord/vm-ctrl");
    fs::create_dir_all(&ctrl).unwrap();
    for args in [
        &["up"][..],
        &["status"],
        &["logs"],
        &["policy", "--render"],
        &["policy", "--diff"],
        &["why", "--path", "/etc/hosts", "--op", "read"],
        &["exec", "--", "true"],
        &["shell"],
        &["down"],
        &["rm", "--yes"],
    ] {
        fs::write(ctrl.join("vm-state.json"), "not json").unwrap();
        let out = h.run_in(&proj, args, &[]);
        let said = stdout_and_stderr(&out);
        assert_ne!(out.status.code(), Some(0), "{args:?}: {said}");
        assert!(said.contains("VM state"), "{args:?}: {said}");
        assert!(ctrl.join("vm-state.json").exists(), "{args:?}: {said}");
    }
}

/// Manifest keys a guest can't honor are refused; none is dropped in silence.
#[test]
fn up_vm_names_the_manifest_keys_it_cannot_apply() {
    let h = TempHarness::new("manifestkeys");
    let proj = h.root.join("vmkeys");
    let up = |extra: &str| {
        write_project_manifest(&proj, "vmkeys", "nix");
        let path = proj.join("devcroft.toml");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{text}\n{extra}")).unwrap();
        let out = h.run_in(&proj, &["up", "--vm"], &[]);
        (out.status.code(), stdout_and_stderr(&out))
    };
    for (extra, says) in [
        (
            "[runtime]\ngeneration = 9999\n",
            "pins runtime generation 9999",
        ),
        (
            "[ssh]\nforward_agent = true\n",
            "`[ssh] forward_agent` is not supported in VM mode",
        ),
    ] {
        let (code, said) = up(extra);
        assert_eq!(code, Some(2), "{said}");
        assert!(said.contains("config: ") && said.contains(says), "{said}");
        assert!(!h.home.join(".local/share/devcroft/vmkeys").exists());
    }
    let (_, said) = up(&format!(
        "[runtime]\ngeneration = {}\n\n[identity]\nuser = \"alice\"\n",
        devcroft::runtime::GENERATION
    ));
    assert!(!said.contains("pins runtime"), "{said}");
}

/// `policy --render --vm` shows every port the guest is given, and the guest's
/// own egress port can't be declared.
#[test]
fn vm_policy_shows_declared_ports_and_refuses_the_relay_port() {
    let h = TempHarness::new("vmports");
    let proj = h.root.join("vmports");
    let render = |network: &str| {
        write_project_manifest(&proj, "vmports", "nix");
        let path = proj.join("devcroft.toml");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{text}\n[network]\n{network}")).unwrap();
        let out = h.run_in(&proj, &["policy", "--render", "--vm"], &[]);
        (out.status.code(), stdout_and_stderr(&out))
    };
    let (code, text) =
        render("ports = [5432]\nloopback = \"any\"\n\n[network.services]\nweb = { port = 8000 }\n");
    assert_eq!(code, Some(0), "{text}");
    for line in [
        "identity: devcroft (uid 1000, gid 1000) in the guest",
        "guest-file: /etc/passwd (read; origin: identity)",
        "listen-port: 5432 (guest loopback; origin: manifest:network.ports)",
        "listen-port: 8000 (guest loopback; origin: manifest:network.services)",
        "listen-port: any (guest loopback; origin: manifest:network.loopback)",
    ] {
        assert!(text.contains(line), "{line}: {text}");
    }
    let (code, text) = render("ports = [18080]\n");
    assert_eq!(code, Some(0), "no relay without egress: {text}");
    let (code, text) = render("ports = [18080]\nallow = [\"crates.io\"]\n");
    assert_eq!(code, Some(2), "{text}");
    assert!(text.contains("18080"), "{text}");
}

/// A guest's sessions are the sandbox's own user, as on native Linux: uid 1000
/// with the manifest's name, no way back to root, and files in the project that
/// belong to the host's user whoever wrote them.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn real_libkrun_vm_sessions_run_as_the_sandbox_user_e2e() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let mut h = TempHarness::new("user");
    let Some(bundle) = local_bundle(&h, "kernel-virtiofs", "stage-b-shares") else {
        eprintln!(
            "skipping real_libkrun_vm_sessions_run_as_the_sandbox_user_e2e: local microVM artifacts absent"
        );
        return;
    };
    h.sandbox_to_cleanup = Some("vmuser".into());
    let proj = h.root.join("vmuser");
    write_project_manifest(&proj, "vmuser", "flox");
    let path = proj.join("devcroft.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        format!("{text}\n[network]\nports = [80]\n\n[identity]\nuser = \"alice\"\n"),
    )
    .unwrap();
    fs::write(proj.join("from-host"), "host").unwrap();
    fs::set_permissions(proj.join("from-host"), fs::Permissions::from_mode(0o600)).unwrap();
    let out = h.run_in(
        &proj,
        &["up", "--vm", "--vm-manifest", bundle.to_str().unwrap()],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stdout_and_stderr(&out));

    let ok = |script: &str| {
        let (code, out, err) = exec_sh(&h, &proj, script);
        assert_eq!(code, 0, "{script}: {out}{err}");
        out.trim().to_owned()
    };
    assert_eq!(
        ok("id -u; id -g; id -un; id -gn; whoami"),
        "1000\n1000\nalice\nalice\nalice"
    );
    assert_eq!(ok("echo $USER $LOGNAME"), "alice alice");
    assert!(ok("cat /etc/passwd").contains(&format!(":1000:1000::{}:", ok("echo $HOME"))));
    // Root's capabilities are gone for good, but the one that binds port 80.
    let caps = |mask: &str| {
        let status = ok("cat /proc/self/status");
        for set in ["CapPrm", "CapEff", "CapAmb"] {
            assert!(status.contains(&format!("{set}:\t{mask}")), "{status}");
        }
        assert!(status.contains("NoNewPrivs:\t1"), "{status}");
    };
    caps("0000000000000400");
    for script in [
        "/bin/busybox chown 0 from-host && [ \"$(stat -c %u from-host)\" = 0 ]",
        "cat /dev/vdb",
        "echo x > /etc/passwd",
        "/bin/busybox mount -t tmpfs none /tmp",
    ] {
        let (code, out, _) = exec_sh(&h, &proj, script);
        assert_ne!(code, 0, "{script}: {out}");
    }

    // The project, HOME and scratch belong to it, whoever wrote the files.
    assert_eq!(ok("cat from-host; stat -c %u from-host"), "host1000");
    ok(
        "echo guest > from-guest; echo more >> from-host; mkdir -p d; mv from-guest d/; \
        echo h > \"$HOME/h\"; echo t > \"$TMPDIR/t\"; chmod 700 d",
    );
    let uid = fs::metadata(&proj).unwrap().uid();
    for file in ["d", "d/from-guest", "from-host"] {
        assert_eq!(fs::metadata(proj.join(file)).unwrap().uid(), uid, "{file}");
    }
    fs::write(proj.join("d/from-guest"), "host again\n").unwrap();
    assert_eq!(ok("cat d/from-guest; rm -r d"), "host again");

    // A declared port below 1024 is the policy's to grant, not root's.
    ok("/bin/busybox nc -l -p 80 -w 1 </dev/null 2>/dev/null; [ $? -ne 127 ]");
    let (_, _, err) = exec_sh(&h, &proj, "/bin/busybox nc -l -p 80 -w 1 </dev/null");
    assert!(!err.contains("Permission denied"), "{err}");

    // SSH sessions and terminals are the same user.
    let ssh = h.run_in(&proj, &["ssh", "vmuser", "--", "id -un; tty || true"], &[]);
    assert!(
        stdout_and_stderr(&ssh).contains("alice"),
        "{}",
        stdout_and_stderr(&ssh)
    );
    let status = stdout_and_stderr(&h.run_in(&proj, &["status"], &[]));
    assert!(
        status.contains("identity: alice (uid 1000, gid 1000)"),
        "{status}"
    );

    // With no such port there is none at all, and another name restarts the VM.
    fs::write(&path, format!("{text}\n[identity]\nuser = \"bob\"\n")).unwrap();
    let out = h.run_in(
        &proj,
        &["up", "--vm", "--vm-manifest", bundle.to_str().unwrap()],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stdout_and_stderr(&out));
    assert_eq!(ok("id -un"), "bob");
    caps("0000000000000000");
}

/// `[network] ports` and `loopback` in a real guest: a declared port can be
/// listened on, 8080 included, and reached from the host over SSH; any other is
/// denied; a changed list restarts the VM; `any` opens them all.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn real_libkrun_vm_listens_on_declared_ports_e2e() {
    let mut h = TempHarness::new("ports");
    let Some(bundle) = local_bundle(&h, "kernel-virtiofs", "stage-b-shares") else {
        eprintln!(
            "skipping real_libkrun_vm_listens_on_declared_ports_e2e: local microVM artifacts absent"
        );
        return;
    };
    h.sandbox_to_cleanup = Some("vmports".into());
    let proj = h.root.join("vmports");
    let up = |network: &str| {
        write_project_manifest(&proj, "vmports", "flox");
        let path = proj.join("devcroft.toml");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{text}\n[network]\n{network}")).unwrap();
        let out = h.run_in(
            &proj,
            &["up", "--vm", "--vm-manifest", bundle.to_str().unwrap()],
            &[],
        );
        assert_eq!(out.status.code(), Some(0), "{}", stdout_and_stderr(&out));
    };
    // A server and its client, both in the guest. The client isn't `nc`, which
    // binds port 0 before it connects, and that port isn't declared.
    let serves = |port: u16| {
        exec_sh(
            &h,
            &proj,
            &format!(
                "printf 'HTTP/1.0 200 OK\\r\\n\\r\\nserved-{port}\\n' | /bin/busybox nc -l -p {port} -w 5 & \
                 n=0; while [ $n -lt 20 ]; do \
                 /bin/busybox wget -q -T 2 -O - http://127.0.0.1:{port}/ && exit 0; \
                 n=$((n+1)); sleep 0.1; done; exit 9"
            ),
        )
    };
    let listens = |port: u16| {
        let (code, out, err) = serves(port);
        assert_eq!(code, 0, "{port}: {out}{err}");
        assert!(
            out.contains(&format!("served-{port}")),
            "{port}: {out}{err}"
        );
    };
    let denied = |port: u16| {
        let (code, out, err) = serves(port);
        assert_ne!(code, 0, "{port}: {out}{err}");
        assert!(err.contains("Permission denied"), "{port}: {err}");
        assert!(!out.contains("served"), "{port}: {out}");
    };

    up("ports = [5555, 8080]\n");
    listens(5555);
    listens(8080);
    denied(5556);
    denied(8081);
    let status = stdout_and_stderr(&h.run_in(&proj, &["status"], &[]));
    assert!(status.contains("listen-ports: 5555, 8080"), "{status}");

    // From the host, through the sandbox's own SSH.
    let free_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut tunnel = Command::new(devcroft_bin())
        .args(["ssh", "-N", "-L"])
        .arg(format!("127.0.0.1:{free_port}:127.0.0.1:5555"))
        .arg("vmports")
        .current_dir(&proj)
        .env("HOME", &h.home)
        .env("XDG_CONFIG_HOME", &h.xdg_config)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut got = String::new();
    std::thread::scope(|s| {
        s.spawn(|| exec_sh(&h, &proj, "echo to-host | /bin/busybox nc -l -p 5555 -w 10"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while got.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", free_port)) {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.read_to_string(&mut got);
            }
        }
    });
    let _ = tunnel.kill();
    let _ = tunnel.wait();
    assert_eq!(got.trim(), "to-host");

    up("ports = [5556]\n");
    listens(5556);
    denied(5555);
    up("loopback = \"any\"\n");
    listens(7777);
    listens(8081);
    // None declared: none allowed.
    up("");
    denied(5555);
}

/// A VM runs the manifest's `[hooks]` as native does: `post_create` once,
/// `post_start` at every start, in the sandbox, before any session; a failing
/// one fails `up` at layer `keeper`, and its output is in `logs`.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn real_libkrun_vm_runs_manifest_hooks_e2e() {
    let mut h = TempHarness::new("hooks");
    let Some(bundle) = local_bundle(&h, "kernel-virtiofs", "stage-b-shares") else {
        eprintln!(
            "skipping real_libkrun_vm_runs_manifest_hooks_e2e: local microVM artifacts absent"
        );
        return;
    };
    h.sandbox_to_cleanup = Some("vmhooks".into());
    let proj = h.root.join("vmhooks");
    let bundle = bundle.to_str().unwrap().to_owned();
    let write = |create: &str, start: &str| {
        write_project_manifest(&proj, "vmhooks", "flox");
        let path = proj.join("devcroft.toml");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            format!(
                "{text}\n[env.vars]\nHOOK_VAR = \"from-manifest\"\n\n[hooks]\npost_create = {create:?}\npost_start = {start:?}\n"
            ),
        )
        .unwrap();
    };
    let up = |extra: &[&str]| {
        let mut args = vec!["up", "--vm", "--vm-manifest", bundle.as_str()];
        args.extend(extra);
        h.run_in(&proj, &args, &[])
    };
    let order = || fs::read_to_string(proj.join("order")).unwrap_or_default();

    // A failing `post_create` fails `up`, stops the VM, and is owed again.
    write(
        "echo create-output; echo failed >> order; exit 7",
        "echo start >> order",
    );
    let out = up(&[]);
    let text = stdout_and_stderr(&out);
    assert_eq!(out.status.code(), Some(5), "{text}");
    assert!(
        text.contains("keeper: hook `post_create` failed: exited with status 7"),
        "{text}"
    );
    assert_eq!(
        order(),
        "failed\n",
        "post_start must not follow a failed post_create"
    );
    let logs = stdout_and_stderr(&h.run_in(&proj, &["logs"], &[]));
    assert!(logs.contains("create-output"), "{logs}");
    let refused = h.run_in(&proj, &["exec", "--", "/bin/sh", "-c", "true"], &[]);
    assert_eq!(
        refused.status.code(),
        Some(5),
        "{}",
        stdout_and_stderr(&refused)
    );

    // While a hook runs, no session is admitted; then both hooks have run, in
    // Linux, in the project, with a session's environment.
    write(
        "touch running; while [ ! -e go ]; do :; done; echo create-$(uname -s)-$HOOK_VAR >> order",
        "echo start >> order",
    );
    std::thread::scope(|s| {
        let running = s.spawn(|| up(&[]));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
        while !proj.join("running").exists()
            && !running.is_finished()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let early = h.run_in(&proj, &["exec", "--", "/bin/sh", "-c", "true"], &[]);
        fs::write(proj.join("go"), "").unwrap();
        let out = running.join().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", stdout_and_stderr(&out));
        let early_text = stdout_and_stderr(&early);
        assert_eq!(early.status.code(), Some(5), "{early_text}");
        assert!(early_text.contains("have not finished"), "{early_text}");
    });
    assert_eq!(order(), "failed\ncreate-Linux-from-manifest\nstart\n");
    let (code, _, err) = exec_sh(&h, &proj, "true");
    assert_eq!(code, 0, "{err}");

    // An `up` of a running VM runs nothing; a restart runs `post_start` only.
    assert_eq!(up(&[]).status.code(), Some(0));
    assert!(order().ends_with("manifest\nstart\n"), "{}", order());
    assert_eq!(h.run_in(&proj, &["down"], &[]).status.code(), Some(0));
    assert_eq!(up(&[]).status.code(), Some(0));
    assert!(order().ends_with("manifest\nstart\nstart\n"), "{}", order());

    // `--skip-hooks` runs neither, `--recreate` owes `post_create` again.
    let before = order();
    assert_eq!(
        up(&["--recreate", "--yes", "--skip-hooks"]).status.code(),
        Some(0)
    );
    assert_eq!(order(), before);
    let out = up(&["--recreate", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout_and_stderr(&out));
    assert_eq!(
        order(),
        format!("{before}create-Linux-from-manifest\nstart\n")
    );
}

/// `align-vm-runtime-with-native` D6: the project, the sandbox HOME and its
/// scratch directory are the native ones, shared live at their host paths,
/// and guest root reaches no other host path.
#[test]
fn real_libkrun_vm_shared_workspace_home_and_temp_e2e() {
    let mut h = TempHarness::new("shares");
    let Some(manifest_path) = local_bundle(&h, "kernel-virtiofs", "stage-b-shares") else {
        eprintln!(
            "skipping real_libkrun_vm_shared_workspace_home_and_temp_e2e: virtio-fs artifacts absent"
        );
        return;
    };
    h.sandbox_to_cleanup = Some("vmshareproj".into());
    let proj = h.root.join("vmshareproj");
    // Not nix: a nix project would first be prepared, and this test is about
    // the shares alone.
    write_project_manifest(&proj, "vmshareproj", "flox");
    fs::create_dir_all(proj.join("crates/core")).unwrap();
    fs::write(proj.join("hello.txt"), "from-host\n").unwrap();
    let proj = fs::canonicalize(&proj).unwrap();
    // A host file outside every share, and a link to it from inside one.
    let outside = h.root.join("outside-sentinel");
    fs::write(&outside, "HOST-SECRET-SENTINEL\n").unwrap();
    std::os::unix::fs::symlink(fs::canonicalize(&outside).unwrap(), proj.join("escape")).unwrap();

    let up = h.run_in(
        &proj,
        &[
            "up",
            "--vm",
            "--vm-manifest",
            manifest_path.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(
        up.status.code(),
        Some(0),
        "up --vm failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&up.stdout),
        String::from_utf8_lossy(&up.stderr)
    );

    // Sessions start in the host working directory's path.
    let sub = proj.join("crates/core");
    let (code, out, err) = exec_sh(&h, &sub, "pwd");
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), sub.to_string_lossy(), "{err}");

    // Host edits are visible in the guest, and guest writes on the host.
    let (code, out, err) = exec_sh(
        &h,
        &proj,
        "cat hello.txt && echo from-guest > made-in-guest",
    );
    assert_eq!((code, out.trim()), (0, "from-host"), "{err}");
    assert_eq!(
        fs::read_to_string(proj.join("made-in-guest")).unwrap(),
        "from-guest\n"
    );
    fs::write(proj.join("hello.txt"), "edited-on-host\n").unwrap();
    fs::remove_file(proj.join("made-in-guest")).unwrap();
    let (code, out, err) = exec_sh(
        &h,
        &proj,
        "cat hello.txt; test ! -e made-in-guest && echo gone",
    );
    assert_eq!((code, out.trim()), (0, "edited-on-host\ngone"), "{err}");

    // HOME and TMPDIR are the native sandbox's.
    let home = fs::canonicalize(proj.join(".devcroft/vmshareproj/home")).unwrap();
    let (code, out, err) = exec_sh(
        &h,
        &proj,
        "printf '%s\\n%s\\n' \"$HOME\" \"$TMPDIR\"; echo h > \"$HOME/home-file\"; echo t > \"$TMPDIR/temp-file\"",
    );
    assert_eq!(code, 0, "{err}");
    let mut lines = out.lines();
    assert_eq!(lines.next(), Some(home.to_str().unwrap()));
    let tmpdir = PathBuf::from(lines.next().unwrap());
    assert!(tmpdir.starts_with("/private/tmp"), "{}", tmpdir.display());
    assert_eq!(fs::read_to_string(home.join("home-file")).unwrap(), "h\n");
    assert_eq!(fs::read_to_string(tmpdir.join("temp-file")).unwrap(), "t\n");

    // Guest root follows the link in the guest, never to the host file.
    let (_, out, _) = exec_sh(
        &h,
        &proj,
        "cat escape 2>&1; cat /private/tmp/../../$(echo x) 2>&1",
    );
    assert!(!out.contains("HOST-SECRET-SENTINEL"), "{out}");
    let (_, out, _) = exec_sh(&h, &proj, &format!("cat {} 2>&1", outside.display()));
    assert!(!out.contains("HOST-SECRET-SENTINEL"), "{out}");

    let down = h.run_in(&proj, &["down"], &[]);
    assert_eq!(
        down.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&down.stderr)
    );
    let down_out = String::from_utf8_lossy(&down.stdout);
    assert!(down_out.contains("orderly"), "{down_out}");
    // As native `down`: scratch emptied, HOME kept.
    assert!(!tmpdir.join("temp-file").exists());
    assert!(home.join("home-file").is_file());

    // As native `rm`: HOME and scratch gone, the project's files untouched.
    let rm = h.run_in(&proj, &["rm", "--yes"], &[]);
    assert_eq!(
        rm.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&rm.stderr)
    );
    h.sandbox_to_cleanup = None;
    assert!(!home.exists());
    assert!(!tmpdir.exists());
    assert!(!proj.join(".devcroft").exists());
    assert_eq!(
        fs::read_to_string(proj.join("hello.txt")).unwrap(),
        "edited-on-host\n"
    );
    assert!(proj.join("devcroft.toml").is_file());
}

/// `align-vm-runtime-with-native` 4.2-4.3: a nix project's environment comes
/// from its own flake, prepared for aarch64-linux in a preparation VM, and a
/// session sees the dev shell's tools and variables while keeping the native
/// HOME. Needs network for cache.nixos.org, so it runs only when asked.
#[test]
fn real_libkrun_vm_nix_environment_comes_from_the_project_flake_e2e() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let m = repo_root.join("experiments/microvm");
    let helper = m.join("libkrun/target/debug/devcroft-krun-spike");
    let kernel = m.join("artifacts/kernel-virtiofs/Image");
    let initramfs = m.join("artifacts/stage-b-store/initramfs.cpio");
    let runtime = m.join("artifacts/stage-b-store/runtime.img");
    let prep = m.join("artifacts/prep/prep.img");
    let seed = m.join("artifacts/prep/store.seed.img");
    if ![&helper, &kernel, &initramfs, &runtime, &prep, &seed]
        .iter()
        .all(|p| p.is_file())
    {
        eprintln!(
            "skipping real_libkrun_vm_nix_environment_comes_from_the_project_flake_e2e: artifacts absent"
        );
        return;
    }
    if std::env::var_os("DEVCROFT_E2E_NETWORK").is_none() {
        eprintln!(
            "skipping real_libkrun_vm_nix_environment_comes_from_the_project_flake_e2e: set DEVCROFT_E2E_NETWORK=1 (downloads from cache.nixos.org)"
        );
        return;
    }
    let mut h = TempHarness::new("nix-env");
    h.sandbox_to_cleanup = Some("vmnixproj".into());
    let proj = h.root.join("vmnixproj");
    write_project_manifest(&proj, "vmnixproj", "nix");
    fs::copy(m.join("nix/flake.lock"), proj.join("flake.lock")).unwrap();
    fs::write(
        proj.join("flake.nix"),
        r#"{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/0e251e24a4f24e036a084b6b4b2d2491af4167f4";
  outputs = { self, nixpkgs }: {
    devShells.aarch64-linux.default =
      let pkgs = import nixpkgs { system = "aarch64-linux"; };
      in pkgs.mkShellNoCC {
        packages = [ pkgs.hello ];
        DEVCROFT_FIXTURE_VAR = "from-the-flake";
      };
  };
}
"#,
    )
    .unwrap();
    let proj = fs::canonicalize(&proj).unwrap();

    let inst = h.run_in(
        &proj,
        &[
            "runtime",
            "bundle",
            "install",
            "--helper",
            helper.to_str().unwrap(),
            "--kernel",
            kernel.to_str().unwrap(),
            "--initramfs",
            initramfs.to_str().unwrap(),
            "--runtime",
            runtime.to_str().unwrap(),
            "--prep-image",
            prep.to_str().unwrap(),
            "--store-seed",
            seed.to_str().unwrap(),
            "--version",
            "nix-env-e2e-1",
        ],
        &[],
    );
    assert_eq!(
        inst.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&inst.stderr)
    );

    let up = h.run_in(&proj, &["up", "--vm"], &[]);
    let up_out = String::from_utf8_lossy(&up.stdout);
    assert_eq!(
        up.status.code(),
        Some(0),
        "up --vm failed\nstdout: {up_out}\nstderr: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    assert!(up_out.contains("environment: nix flake"), "{up_out}");
    for line in up_out
        .lines()
        .filter(|l| l.contains("environment:") || l.contains("shell:") || l.contains("base names"))
    {
        eprintln!("first up --vm: {line}");
    }
    // The shell comes from the flake's closure, as native resolution would
    // pick it, and the base names are reported by provenance kind.
    let shell_line = up_out
        .lines()
        .find(|l| l.starts_with("devcroft: shell: "))
        .unwrap_or_else(|| panic!("no shell line: {up_out}"));
    assert!(shell_line.contains("/nix/store/"), "{shell_line}");
    assert!(
        up_out.contains("devcroft: base names by name: "),
        "{up_out}"
    );
    let (code, out, err) = exec_sh(
        &h,
        &proj,
        "echo \"$SHELL\"; case \":$PATH:\" in *:/usr/bin:*|*:/bin:*) echo base-on-path;; esac",
    );
    assert_eq!(code, 0, "{err}");
    let mut lines = out.lines();
    let shell = lines.next().unwrap_or("");
    assert!(shell.starts_with("/nix/store/"), "{out}");
    assert!(shell_line.ends_with(shell), "{shell_line} vs {out}");
    assert_eq!(lines.next(), None, "guest image base is on PATH: {out}");
    // `devcroft shell` starts that shell, as native `shell` starts the one
    // recorded at `up`.
    let sh = h.run_in_with_stdin(&proj, &["shell"], "readlink /proc/$$/exe\nexit\n");
    let sh_out = String::from_utf8_lossy(&sh.stdout);
    assert!(
        sh_out.trim().starts_with("/nix/store/") && sh_out.contains("bash"),
        "shell did not start the closure shell: {sh_out}\nstderr: {}",
        String::from_utf8_lossy(&sh.stderr)
    );

    let (code, out, err) = exec_sh(
        &h,
        &proj,
        "hello; echo \"$DEVCROFT_FIXTURE_VAR\"; command -v hello; echo \"$HOME\"",
    );
    assert_eq!(code, 0, "{err}");
    let mut lines = out.lines();
    assert_eq!(lines.next(), Some("Hello, world!"), "{out}");
    assert_eq!(lines.next(), Some("from-the-flake"), "{out}");
    assert!(
        lines.next().unwrap_or("").starts_with("/nix/store/"),
        "{out}"
    );
    let home = fs::canonicalize(proj.join(".devcroft/vmnixproj/home")).unwrap();
    assert_eq!(lines.next(), Some(home.to_str().unwrap()), "{out}");

    // The store is read-only at runtime.
    let (code, _, _) = exec_sh(&h, &proj, "touch /nix/store/should-fail");
    assert_ne!(code, 0);

    // A second `up` after `down` reuses the prepared store.
    let down = h.run_in(&proj, &["down"], &[]);
    assert!(String::from_utf8_lossy(&down.stdout).contains("orderly"));
    let up2 = h.run_in(&proj, &["up", "--vm"], &[]);
    assert_eq!(
        up2.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&up2.stderr)
    );
    assert!(String::from_utf8_lossy(&up2.stdout).contains("(reused in"));
}

/// `(name or absolute path, kind, path)` per line of a `base.runtime`
/// section of `policy --render`, native or VM: `ls (by name)` is keyed `ls`.
fn parse_base_runtime(render: &str) -> BTreeMap<String, (String, String)> {
    let mut out = BTreeMap::new();
    let Some(section) = render.split("\nbase.runtime ").nth(1) else {
        return out;
    };
    for line in section.lines().skip(1) {
        let Some(line) = line.strip_prefix("  ") else {
            break;
        };
        let Some((lookup, prov)) = line.split_once("  ") else {
            continue;
        };
        let lookup = lookup.trim_end_matches(" (by name)").to_owned();
        let prov = prov.trim();
        let kind = prov.split([':', ' ']).next().unwrap_or("").to_owned();
        let path = prov.rsplit(':').next().unwrap_or("").to_owned();
        let path = if kind == "absent" {
            String::new()
        } else {
            path
        };
        out.insert(lookup, (kind, path));
    }
    out
}

/// `align-vm-runtime-with-native` 5.5: one project, brought up natively and
/// then in a VM, records the same provenance kind for every base name in
/// both lookup forms, and every entry of the VM record is what runs in the
/// guest.
#[test]
fn real_libkrun_vm_base_runtime_matches_native_for_the_same_project_e2e() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let m = repo_root.join("experiments/microvm");
    let helper = m.join("libkrun/target/debug/devcroft-krun-spike");
    let kernel = m.join("artifacts/kernel-virtiofs/Image");
    let initramfs = m.join("artifacts/stage-b-store/initramfs.cpio");
    let runtime = m.join("artifacts/stage-b-store/runtime.img");
    let prep = m.join("artifacts/prep/prep.img");
    let seed = m.join("artifacts/prep/store.seed.img");
    let name = "real_libkrun_vm_base_runtime_matches_native_for_the_same_project_e2e";
    if ![&helper, &kernel, &initramfs, &runtime, &prep, &seed]
        .iter()
        .all(|p| p.is_file())
    {
        eprintln!("skipping {name}: artifacts absent");
        return;
    }
    if std::env::var_os("DEVCROFT_E2E_NETWORK").is_none() {
        eprintln!("skipping {name}: set DEVCROFT_E2E_NETWORK=1 (downloads from cache.nixos.org)");
        return;
    }
    if !devcroft::policy::backend_supported() || !devcroft::provider::host_can_build_nix_closures()
    {
        eprintln!(
            "skipping {name}: the native half needs a sandbox backend and a usable Nix store"
        );
        return;
    }
    let mut h = TempHarness::new_short("par");
    h.sandbox_to_cleanup = Some("parityproj".into());
    let proj = h.root.join("parityproj");
    write_project_manifest(&proj, "parityproj", "nix");
    fs::copy(m.join("nix/flake.lock"), proj.join("flake.lock")).unwrap();
    fs::write(
        proj.join("flake.nix"),
        r#"{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/0e251e24a4f24e036a084b6b4b2d2491af4167f4";
  outputs = { self, nixpkgs }:
    let shell = system:
      let pkgs = import nixpkgs { inherit system; };
      in pkgs.mkShellNoCC { packages = [ pkgs.hello ]; };
    in {
      devShells.aarch64-darwin.default = shell "aarch64-darwin";
      devShells.aarch64-linux.default = shell "aarch64-linux";
    };
}
"#,
    )
    .unwrap();
    let proj = fs::canonicalize(&proj).unwrap();

    // Native resolves the flake on the host, so it needs an approved checkout.
    h.trust(&proj);
    let up = h.run_in(&proj, &["up"], &[]);
    assert_eq!(
        up.status.code(),
        Some(0),
        "native up failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&up.stdout),
        String::from_utf8_lossy(&up.stderr)
    );
    let render = h.run_in(&proj, &["policy", "--render"], &[]);
    let native = parse_base_runtime(&String::from_utf8_lossy(&render.stdout));
    assert!(
        !native.is_empty(),
        "no native base.runtime: {}",
        String::from_utf8_lossy(&render.stdout)
    );
    let rm = h.run_in(&proj, &["rm", "--yes"], &[]);
    assert_eq!(
        rm.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&rm.stderr)
    );

    // VM.
    let inst = h.run_in(
        &proj,
        &[
            "runtime",
            "bundle",
            "install",
            "--helper",
            helper.to_str().unwrap(),
            "--kernel",
            kernel.to_str().unwrap(),
            "--initramfs",
            initramfs.to_str().unwrap(),
            "--runtime",
            runtime.to_str().unwrap(),
            "--prep-image",
            prep.to_str().unwrap(),
            "--store-seed",
            seed.to_str().unwrap(),
            "--version",
            "parity-e2e-1",
        ],
        &[],
    );
    assert_eq!(
        inst.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&inst.stderr)
    );
    let up = h.run_in(&proj, &["up", "--vm"], &[]);
    assert_eq!(
        up.status.code(),
        Some(0),
        "up --vm failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&up.stdout),
        String::from_utf8_lossy(&up.stderr)
    );
    let render = h.run_in(&proj, &["policy", "--render"], &[]);
    let vm = parse_base_runtime(&String::from_utf8_lossy(&render.stdout));

    // The same kind for every base name, in both lookup forms.
    let mut differences = Vec::new();
    for (lookup, (kind, path)) in &native {
        match vm.get(lookup) {
            Some((vm_kind, _)) if vm_kind == kind => {}
            Some((vm_kind, vm_path)) => differences.push(format!(
                "{lookup}: native {kind}:{path}, VM {vm_kind}:{vm_path}"
            )),
            None => differences.push(format!("{lookup}: native {kind}, not in the VM record")),
        }
    }
    for lookup in vm.keys().filter(|k| !native.contains_key(*k)) {
        differences.push(format!("{lookup}: in the VM record only"));
    }
    let count = |r: &BTreeMap<String, (String, String)>| {
        let mut c: BTreeMap<&str, usize> = BTreeMap::new();
        for (kind, _) in r.values() {
            *c.entry(kind).or_default() += 1;
        }
        format!("{c:?}")
    };
    eprintln!("parity: native {}, VM {}", count(&native), count(&vm));
    assert!(
        differences.is_empty(),
        "native and VM disagree:\n{}",
        differences.join("\n")
    );

    // Every VM entry is what runs in the guest: by name, the first
    // executable on `PATH` is the recorded file; by absolute path, it
    // executes exactly when the record says it resolves.
    let mut script = String::from("exec </dev/null\n");
    for (lookup, (kind, path)) in &vm {
        let recorded = if kind == "absent" {
            "/nonexistent"
        } else {
            path
        };
        if lookup.starts_with('/') {
            let n = lookup.rsplit('/').next().unwrap();
            let args = match n {
                "sh" => "-c true",
                "nohup" => "true",
                _ => "--version",
            };
            script.push_str(&format!(
                "{lookup} {args} >/dev/null 2>/dev/null; rc=$?; \
                 if [ '{lookup}' -ef '{recorded}' ]; then same=1; else same=0; fi; \
                 echo \"{lookup}|$rc|$same\"\n"
            ));
        } else {
            script.push_str(&format!(
                "p=; o=$IFS; IFS=:; for d in $PATH; do \
                 if [ -z \"$p\" ] && [ -f \"$d/{lookup}\" ] && [ -x \"$d/{lookup}\" ]; then p=\"$d/{lookup}\"; fi; \
                 done; IFS=$o; \
                 if [ -n \"$p\" ] && [ \"$p\" -ef '{recorded}' ]; then same=1; else same=0; fi; \
                 echo \"{lookup}|$p|$same\"\n"
            ));
        }
    }
    let (code, out, err) = exec_sh(&h, &proj, &script);
    assert_eq!(code, 0, "{err}");
    let mut mismatches = Vec::new();
    for line in out.lines() {
        let mut f = line.splitn(3, '|');
        let (Some(lookup), Some(seen), Some(same)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let resolves = vm.get(lookup).is_some_and(|(k, _)| k != "absent");
        let ran = if lookup.starts_with('/') {
            !matches!(seen, "126" | "127")
        } else {
            !seen.is_empty()
        };
        if ran != resolves || (ran && same != "1") {
            mismatches.push(format!(
                "{lookup}: recorded {:?}, the guest saw {seen:?} (same file: {same})",
                vm.get(lookup)
            ));
        }
    }
    assert_eq!(out.lines().count(), vm.len(), "probe output: {out}\n{err}");
    assert!(
        mismatches.is_empty(),
        "the VM record does not match what runs:\n{}",
        mismatches.join("\n")
    );
}

/// `add-manifest-approval` D7, D9 and D11 in VM mode, without a VM: the
/// user's credentials and brokers follow `devcroft trust`, and the policy
/// names every path the helper keeps from the guest.
#[test]
fn vm_credentials_and_git_state_follow_manifest_approval() {
    let h = TempHarness::new("vm-trust");
    let proj = h.root.join("vmtrustproj");
    fs::create_dir_all(proj.join(".git")).unwrap();
    fs::write(proj.join(".git/config"), "[core]\n\tbare = false\n").unwrap();
    fs::write(
        proj.join("devcroft.toml"),
        "[sandbox]\nname = \"vmtrustproj\"\n\n[env]\nprovider = \"flox\"\n\n[network]\ndefault = \"deny\"\nallow = [\"api.anthropic.com\"]\n",
    )
    .unwrap();
    // `runtime grant` alone is not approval of the checkout.
    h.grant(&proj);
    let user_cfg_dir = h.xdg_config.join("devcroft");
    fs::create_dir_all(&user_cfg_dir).unwrap();
    fs::write(
        user_cfg_dir.join("config.toml"),
        "[credentials]\nenv = [\"MY_TOKEN\"]\n\n[[credentials.broker]]\nhost = \"api.anthropic.com\"\nheader = \"x-api-key\"\nenv = \"ANTHROPIC_API_KEY\"\nendpoint_env = \"ANTHROPIC_BASE_URL\"\n",
    )
    .unwrap();
    let secrets = [("MY_TOKEN", "tok-1"), ("ANTHROPIC_API_KEY", "sk-2")];
    let render = || {
        let out = h.run_in(&proj, &["policy", "--render", "--vm"], &secrets);
        assert_eq!(out.status.code(), Some(0), "{}", stdout_and_stderr(&out));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let why = |args: &[&str]| {
        let mut all = vec!["why", "--vm"];
        all.extend(args);
        let out = h.run_in(&proj, &all, &secrets);
        assert_eq!(out.status.code(), Some(0), "{}", stdout_and_stderr(&out));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let git_config = proj.join(".git/config");
    let git_config = git_config.to_str().unwrap();
    let manifest = proj.join("devcroft.toml");
    let manifest = manifest.to_str().unwrap();

    let untrusted = render();
    assert!(
        untrusted.contains("withheld: user credential `MY_TOKEN`"),
        "{untrusted}"
    );
    assert!(
        untrusted.contains("withheld: user broker `ANTHROPIC_API_KEY`"),
        "{untrusted}"
    );
    assert!(!untrusted.contains("credential-clear-env:"), "{untrusted}");
    assert!(!untrusted.contains("  broker: "), "{untrusted}");
    assert!(untrusted.contains("read-only: "), "{untrusted}");
    assert!(untrusted.contains(".git/hooks"), "{untrusted}");
    assert!(
        !proj.join(".git/hooks").exists(),
        "rendering a policy must not write to the checkout"
    );
    assert!(why(&["--env", "MY_TOKEN"]).starts_with("DENIED"));
    assert!(why(&["--env", "ANTHROPIC_API_KEY"]).starts_with("DENIED"));
    assert!(why(&["--path", git_config, "--op", "write"]).starts_with("DENIED"));
    assert!(why(&["--path", git_config, "--op", "read"]).starts_with("ALLOWED"));
    assert!(why(&["--path", manifest, "--op", "read"]).starts_with("DENIED"));

    h.trust(&proj);
    let trusted = render();
    assert!(!trusted.contains("withheld:"), "{trusted}");
    assert!(
        trusted.contains("credential-clear-env: MY_TOKEN"),
        "{trusted}"
    );
    assert!(
        trusted.contains("broker: ANTHROPIC_API_KEY -> "),
        "{trusted}"
    );
    assert!(!trusted.contains("read-only: "), "{trusted}");
    // The guest's own identity files, which the policy above names too.
    assert!(why(&["--path", "/etc/passwd", "--op", "read"]).starts_with("ALLOWED"));
    assert!(why(&["--path", "/etc/passwd", "--op", "write"]).starts_with("DENIED"));
    assert!(why(&["--path", "/etc/shadow", "--op", "read"]).starts_with("DENIED"));
    assert!(why(&["--env", "MY_TOKEN"]).starts_with("ALLOWED"));
    assert!(why(&["--path", git_config, "--op", "write"]).starts_with("ALLOWED"));
    assert!(why(&["--path", manifest, "--op", "read"]).starts_with("DENIED"));

    // One changed byte ends the approval.
    let text = fs::read_to_string(manifest).unwrap();
    fs::write(manifest, format!("{text}\n")).unwrap();
    h.grant(&proj);
    assert!(render().contains("withheld: user credential `MY_TOKEN`"));
}

/// `add-manifest-approval` D7-D9 and D11 in a real guest: the helper's host
/// profile keeps the manifest hidden and an untrusted checkout's Git state
/// read-only, case aliases included, while the rest of the share stays
/// writable; and an instance that started approved refuses new sessions once
/// the approval is revoked.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn real_libkrun_vm_protects_manifest_and_untrusted_git_state_e2e() {
    let mut h = TempHarness::new("protect-e2e");
    let Some(manifest_path) = local_bundle(&h, "kernel-virtiofs", "stage-b-shares") else {
        eprintln!(
            "skipping real_libkrun_vm_protects_manifest_and_untrusted_git_state_e2e: artifacts absent"
        );
        return;
    };
    let manifest_path = manifest_path.to_str().unwrap().to_owned();
    h.sandbox_to_cleanup = Some("vmprotproj".into());
    let proj = h.root.join("vmprotproj");
    write_project_manifest(&proj, "vmprotproj", "flox");
    fs::create_dir_all(proj.join(".git/hooks")).unwrap();
    let git_config = "[core]\n\tbare = false\n";
    fs::write(proj.join(".git/config"), git_config).unwrap();
    let manifest_bytes = fs::read(proj.join("devcroft.toml")).unwrap();
    let user_cfg_dir = h.xdg_config.join("devcroft");
    fs::create_dir_all(&user_cfg_dir).unwrap();
    fs::write(
        user_cfg_dir.join("config.toml"),
        "[credentials]\nenv = [\"MY_TOKEN\"]\n",
    )
    .unwrap();
    let secret = [("MY_TOKEN", "tok-only-when-trusted")];
    let up = |extra: &[&str]| {
        let mut args = vec!["up", "--vm", "--vm-manifest", &manifest_path];
        args.extend(extra);
        let out = h.run_in(&proj, &args, &secret);
        assert_eq!(out.status.code(), Some(0), "{}", stdout_and_stderr(&out));
        stdout_and_stderr(&out)
    };
    let sh = |script: &str| h.run_in(&proj, &["exec", "--", "/bin/sh", "-c", script], &[]);
    let allowed = |script: &str| {
        let out = sh(script);
        assert_eq!(
            out.status.code(),
            Some(0),
            "`{script}` must succeed: {}",
            stdout_and_stderr(&out)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let denied = |script: &str| {
        let out = sh(script);
        assert!(
            !matches!(out.status.code(), Some(0) | None),
            "`{script}` must fail: {}",
            stdout_and_stderr(&out)
        );
    };

    let first = up(&[]);
    assert!(
        first.contains("withheld user credential `MY_TOKEN`"),
        "{first}"
    );
    assert_eq!(allowed("printf %s \"${MY_TOKEN-unset}\""), "unset");

    for script in [
        "cat devcroft.toml",
        "cat DEVCROFT.TOML",
        "echo x >> devcroft.toml",
        "echo x >> Devcroft.Toml",
        "rm devcroft.toml",
        "echo x > other.toml && mv other.toml devcroft.toml",
        "ln devcroft.toml alias.toml && cat alias.toml",
        "echo x >> .git/config",
        "echo x >> .GIT/CONFIG",
        "echo x > .git/hooks/pre-commit",
        "echo x > .git/HOOKS/pre-commit",
        "mv .git .git-aside",
        "mv .git/hooks .git/hooks-aside",
        "ln .git/config cfg-alias && echo x >> cfg-alias",
    ] {
        denied(script);
    }
    // `rm -f` reports success for a file it can't see, so only the host tells.
    sh("rm -f devcroft.toml DEVCROFT.TOML; rm -rf .git/hooks .git/config");
    assert!(proj.join("devcroft.toml").is_file());
    assert!(proj.join(".git/hooks").is_dir());
    // The denials are those paths, not the share or the whole `.git`.
    assert_eq!(allowed("cat .git/config"), git_config);
    allowed("echo ref > .git/HEAD && echo built > out.txt");
    assert_eq!(fs::read_to_string(proj.join("out.txt")).unwrap(), "built\n");
    assert_eq!(
        fs::read(proj.join("devcroft.toml")).unwrap(),
        manifest_bytes
    );
    assert_eq!(
        fs::read_to_string(proj.join(".git/config")).unwrap(),
        git_config
    );
    assert_eq!(fs::read_dir(proj.join(".git/hooks")).unwrap().count(), 0);

    // Approved: the credential arrives and Git state is the user's again.
    h.trust(&proj);
    let second = up(&[]);
    assert!(!second.contains("withheld"), "{second}");
    assert_eq!(
        allowed("printf %s \"${MY_TOKEN-unset}\""),
        "tok-only-when-trusted"
    );
    allowed("echo '# local' >> .git/config");
    denied("cat devcroft.toml");

    let revoke = h.run_in(&proj, &["trust", "--revoke"], &[]);
    assert_eq!(
        revoke.status.code(),
        Some(0),
        "{}",
        stdout_and_stderr(&revoke)
    );
    let refused = sh("true");
    assert_eq!(
        refused.status.code(),
        Some(2),
        "{}",
        stdout_and_stderr(&refused)
    );
    // `up` again starts without the approval, and without the credential.
    let third = up(&[]);
    assert!(third.contains("withheld user credential"), "{third}");
    assert_eq!(allowed("printf %s \"${MY_TOKEN-unset}\""), "unset");
    denied("echo x >> .git/config");
}

/// `align-vm-runtime-with-native` 4.5: the committed files of
/// `samples/nix-flake-sample` come up in a VM and its crate builds there with
/// the flake's own toolchain. The one addition is the crates.io grant, because
/// neither mode runs the flake's `shellHook`, which would fetch at `up`.
#[test]
fn real_libkrun_vm_nix_flake_sample_builds_and_runs_e2e() {
    let name = "real_libkrun_vm_nix_flake_sample_builds_and_runs_e2e";
    let Some((h, proj)) = vm_sample_up(
        name,
        "nix-flake-sample",
        &[
            "Cargo.lock",
            "Cargo.toml",
            "src/main.rs",
            "flake.lock",
            "flake.nix",
        ],
        "\n[network]\nallow = [\"index.crates.io\", \"static.crates.io\"]\n",
    ) else {
        return;
    };
    let help = vm_build_and_run_citytime(&h, &proj, "--help");
    assert!(help.contains("Usage: citytime"), "{help}");
}

/// `align-vm-runtime-with-native` 4.6, devbox: the committed files of
/// `samples/devbox-citytime-sample` come up in a VM and build there, and the
/// project keeps no `.devbox/`, which on the host holds the native profile.
#[test]
fn real_libkrun_vm_devbox_sample_builds_and_runs_e2e() {
    let name = "real_libkrun_vm_devbox_sample_builds_and_runs_e2e";
    let Some((h, proj)) = vm_sample_up(
        name,
        "devbox-citytime-sample",
        &[
            "Cargo.lock",
            "Cargo.toml",
            "src/main.rs",
            "devbox.json",
            "devbox.lock",
        ],
        "",
    ) else {
        return;
    };
    assert!(!proj.join(".devbox").exists());
    let status = h.run_in(&proj, &["status"], &[]);
    let status = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(status.contains("environment: devbox, store "), "{status}");
    let env = h.run_in(&proj, &["exec", "--", "env"], &[]);
    let env = String::from_utf8_lossy(&env.stdout).into_owned();
    assert!(
        env.contains(&format!(
            "DEVBOX_PROJECT_ROOT={}\n",
            fs::canonicalize(&proj).unwrap().display()
        )),
        "{env}"
    );
    assert!(!env.contains("/tmp/devbox-project"), "{env}");
    assert!(!env.contains("DEVCROFT_PROFILE"), "{env}");
    // devbox fixes the toolchain; the preparation's own Nix is not part of it.
    let nix = h.run_in(&proj, &["exec", "--", "sh", "-c", "command -v nix"], &[]);
    assert_ne!(nix.status.code(), Some(0), "{}", stdout_and_stderr(&nix));
    let out = vm_build_and_run_citytime(&h, &proj, "version");
    assert!(!out.trim().is_empty());
}

/// `align-vm-runtime-with-native` 4.6, devenv: `samples/devenv-sample` comes up
/// in a VM with its packages and `env`, the project keeps no `.devenv/`, and
/// `up` says that `enterShell` did not run.
#[test]
fn real_libkrun_vm_devenv_sample_provides_its_environment_e2e() {
    let name = "real_libkrun_vm_devenv_sample_provides_its_environment_e2e";
    let Some((h, proj)) = vm_sample_up(
        name,
        "devenv-sample",
        &["devenv.lock", "devenv.nix", "devenv.yaml"],
        "",
    ) else {
        return;
    };
    assert!(!proj.join(".devenv").exists());
    // `enterShell` leaves this marker where it runs.
    assert!(!proj.join(".devcroft-sample").exists());
    let out = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "sh",
            "-c",
            "command -v rg jq && rg --version && echo '{\"a\":41}' | jq '.a + 1' && env",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stdout_and_stderr(&out));
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(
        out.lines()
            .take(2)
            .filter(|l| l.starts_with("/nix/store/"))
            .count(),
        2,
        "{out}"
    );
    assert!(out.lines().any(|l| l == "42"), "{out}");
    assert!(out.lines().any(|l| l == "DEVCROFT_SAMPLE=devenv"), "{out}");
    let root = fs::canonicalize(&proj).unwrap();
    assert!(
        out.contains(&format!("DEVENV_ROOT={}\n", root.display())),
        "{out}"
    );
    for absent in ["/tmp/devcroft-project", "buildPhase=", "no-cert-file"] {
        assert!(!out.contains(absent), "{absent}: {out}");
    }
}

/// The services a devenv project declares are named, not dropped in silence,
/// and `devenv.nix` can import another file of the project.
#[test]
fn real_libkrun_vm_devenv_names_services_and_reads_imports_e2e() {
    let name = "real_libkrun_vm_devenv_names_services_and_reads_imports_e2e";
    let Some((h, proj, up)) = vm_sample_attempt(
        name,
        "devenv-sample",
        &["devenv.lock", "devenv.nix", "devenv.yaml"],
        "",
        |proj| {
            fs::create_dir(proj.join("nix")).unwrap();
            fs::write(
                proj.join("nix/extra.nix"),
                "{ ... }: { env.DEVCROFT_IMPORTED = \"yes\"; processes.ticker.exec = \"sleep 60\"; }\n",
            )
            .unwrap();
            let nix = fs::read_to_string(proj.join("devenv.nix")).unwrap();
            fs::write(
                proj.join("devenv.nix"),
                nix.replacen("{\n  #", "{\n  imports = [ ./nix/extra.nix ];\n  #", 1),
            )
            .unwrap();
        },
    ) else {
        return;
    };
    let text = stdout_and_stderr(&up);
    assert_eq!(up.status.code(), Some(0), "{text}");
    assert_eq!(text.matches("warning: VM mode does not run").count(), 1);
    assert!(text.contains("the devenv services (ticker)"), "{text}");
    let out = h.run_in(
        &proj,
        &["exec", "--", "sh", "-c", "echo \"$DEVCROFT_IMPORTED\""],
        &[],
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "yes");
}

/// A `devbox.lock` that lacks an entry devbox needs is refused, and stays as
/// the project had it (the case native `up` restores and refuses).
#[test]
fn real_libkrun_vm_devbox_refuses_a_lock_it_would_rewrite_e2e() {
    let name = "real_libkrun_vm_devbox_refuses_a_lock_it_would_rewrite_e2e";
    let Some((_h, proj, up)) = vm_sample_attempt(
        name,
        "devbox-citytime-sample",
        &["devbox.json", "devbox.lock"],
        "",
        |proj| {
            let path = proj.join("devbox.lock");
            let mut lock: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let packages = lock["packages"].as_object_mut().unwrap();
            packages.retain(|key, _| !key.starts_with("github:"));
            fs::write(&path, serde_json::to_vec_pretty(&lock).unwrap()).unwrap();
        },
    ) else {
        return;
    };
    let text = stdout_and_stderr(&up);
    assert_eq!(up.status.code(), Some(3), "{text}");
    assert!(text.contains("devbox.lock does not pin"), "{text}");
    let lock = fs::read_to_string(proj.join("devbox.lock")).unwrap();
    assert!(!lock.contains("github:NixOS/nixpkgs/nixpkgs-unstable"));
}

/// `align-vm-runtime-with-native` 4.6, flox: the sample's locked Rust is
/// activated for the guest without the project's hook and builds the project.
#[test]
fn real_libkrun_vm_flox_sample_builds_and_runs_e2e() {
    let name = "real_libkrun_vm_flox_sample_builds_and_runs_e2e";
    let Some((h, proj, up)) = vm_sample_attempt(
        name,
        "flox-clap-sample",
        &[
            "Cargo.lock",
            "Cargo.toml",
            "src/main.rs",
            ".flox/env.json",
            ".flox/env/manifest.toml",
            ".flox/env/manifest.lock",
        ],
        "\n[network]\ndefault = \"deny\"\nallow = [\"index.crates.io\", \"static.crates.io\"]\n",
        |_| {},
    ) else {
        return;
    };
    let text = stdout_and_stderr(&up);
    assert_eq!(up.status.code(), Some(0), "{text}");
    assert!(text.contains("environment: flox, store "), "{text}");
    assert!(text.contains("does not run `[hook] on-activate`"), "{text}");
    // Flox wrote nothing into the project, and its hook did not run.
    for absent in [".flox/run", ".flox/cache", ".flox/log", ".cargo"] {
        assert!(!proj.join(absent).exists(), "{absent}");
    }
    let env = h.run_in(&proj, &["exec", "--", "env"], &[]);
    let env = String::from_utf8_lossy(&env.stdout).into_owned();
    let root = fs::canonicalize(&proj).unwrap();
    assert!(
        env.contains(&format!("FLOX_ENV_PROJECT={}\n", root.display())),
        "{env}"
    );
    assert!(env.contains("\nFLOX_ENV=/nix/store/"), "{env}");
    for absent in [
        "/tmp/devcroft-project",
        "/tmp/flox-home",
        "/tmp/prep-home",
        "/bin/.",
        "/prep/",
        "NIX_CONFIG",
        "_FLOX_HOOK_DIFF",
    ] {
        assert!(!env.contains(absent), "{absent}: {env}");
    }
    let help = vm_build_and_run_citytime(&h, &proj, "--help");
    assert!(help.contains("Usage: citytime"), "{help}");
}

/// 4.6, flox: `[vars]` and python arrive, a declared service is named, and a
/// package cache.nixos.org does not serve is refused by name.
#[test]
fn real_libkrun_vm_flox_names_services_and_unserved_packages_e2e() {
    let name = "real_libkrun_vm_flox_names_services_and_unserved_packages_e2e";
    let files = [
        ".flox/env.json",
        ".flox/env/manifest.toml",
        ".flox/env/manifest.lock",
    ];
    let edit_env = |proj: &Path, from: &str, to: &str| {
        for file in &files[1..] {
            let path = proj.join(file);
            let text = fs::read_to_string(&path).unwrap();
            fs::write(path, text.replace(from, to)).unwrap();
        }
    };
    let Some((h, proj, up)) = vm_sample_attempt(name, "flox-services-sample", &files, "", |proj| {
        edit_env(proj, "[vars]", "[vars]\nGREETING = \"it's here\"");
        let lock = proj.join(files[2]);
        let mut doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&lock).unwrap()).unwrap();
        doc["manifest"]["vars"] = serde_json::json!({"GREETING": "it's here"});
        fs::write(lock, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    }) else {
        return;
    };
    let text = stdout_and_stderr(&up);
    assert_eq!(up.status.code(), Some(0), "{text}");
    assert!(
        text.contains("VM mode does not run the flox services (api) yet"),
        "{text}"
    );
    // No package here puts a shell on `PATH`, and native finds the one the
    // closure already depends on (`src/shell.rs`); so does a guest.
    let shell = text
        .lines()
        .find_map(|l| l.strip_prefix("devcroft: shell: "))
        .unwrap_or_default();
    assert!(
        shell.starts_with("/nix/store/") && shell.contains("-bash-") && shell.ends_with("/bin/sh"),
        "{text}"
    );
    assert!(!text.contains("this environment has no shell"), "{text}");
    let started = h.run_in(&proj, &["exec", "--", "readlink", "-f", "/bin/sh"], &[]);
    let started = String::from_utf8_lossy(&started.stdout).into_owned();
    assert_eq!(
        started.rsplit_once('/').map(|p| p.0),
        shell.rsplit_once('/').map(|p| p.0)
    );
    let out = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "sh",
            "-c",
            "echo \"$GREETING\" && python3 -c 'import ssl; print(6 * 7)'",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stdout_and_stderr(&out));
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out, "it's here\n42\n");

    let Some((_h, _proj, up)) =
        vm_sample_attempt(name, "flox-services-sample", &files, "", |proj| {
            let lock = proj.join(files[2]);
            let mut doc: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&lock).unwrap()).unwrap();
            for p in doc["packages"].as_array_mut().unwrap() {
                if p["install_id"] == "process-compose" && p["system"] == "aarch64-linux" {
                    p["outputs"]["out"] =
                        "/nix/store/00000000000000000000000000000000-mine-1.0".into();
                }
            }
            fs::write(lock, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
        })
    else {
        return;
    };
    let text = stdout_and_stderr(&up);
    assert_eq!(up.status.code(), Some(3), "{text}");
    assert!(
        text.contains("flox package `process-compose` could not be fetched"),
        "{text}"
    );
    assert!(!text.contains("flox package `python3`"), "{text}");
}

/// `align-vm-runtime-with-native` 4.7, mise: the Linux sample's locked Go is
/// installed for the guest and builds the project there, offline. Node is added
/// because, unlike Go, it needs the guest's glibc and libstdc++, and its npm
/// starts through `/usr/bin/env`.
#[test]
fn real_libkrun_vm_mise_sample_builds_and_runs_e2e() {
    let name = "real_libkrun_vm_mise_sample_builds_and_runs_e2e";
    let Some((h, proj, up)) = vm_sample_attempt(
        name,
        "mise-sample",
        &["go.mod", "main.go", "mise.lock", "mise.toml"],
        "",
        |proj| {
            let toml = fs::read_to_string(proj.join("mise.toml")).unwrap();
            fs::write(
                proj.join("mise.toml"),
                toml.replacen("[tools]\n", "[tools]\nnode = \"24.0.0\"\n", 1),
            )
            .unwrap();
            let lock = fs::read_to_string(proj.join("mise.lock")).unwrap();
            fs::write(
                proj.join("mise.lock"),
                lock + r#"
[[tools.node]]
version = "24.0.0"
backend = "core:node"
specifiers = ["24.0.0"]

[tools.node."platforms.linux-arm64"]
url = "https://nodejs.org/dist/v24.0.0/node-v24.0.0-linux-arm64.tar.gz"
checksum = "sha256:4104136ddd3d2f167d799f1b21bac72ccf500d80c24be849195f831df6371b83"
"#,
            )
            .unwrap();
        },
    ) else {
        return;
    };
    let text = stdout_and_stderr(&up);
    assert_eq!(up.status.code(), Some(0), "{text}");
    assert!(
        text.contains("environment: mise (artifact), store "),
        "{text}"
    );
    let plan = h.run_in(&proj, &["policy", "--render", "--vm"], &[]);
    let plan = stdout_and_stderr(&plan);
    assert!(
        plan.contains("egress[preparation]: dl.google.com (origin: provider:lock)"),
        "{plan}"
    );
    // An artifact environment has no closure to take a shell from, so it's
    // devcroft's, said as natively.
    assert!(text.contains("devcroft: shell: /runtime/sh"), "{text}");
    assert!(text.contains("this environment has no shell"), "{text}");
    assert!(
        plan.contains("base.runtime (revision") && !plan.contains(" closure:/nix/artifacts"),
        "{plan}"
    );
    assert!(plan.contains(" runtime:gen-"), "{plan}");
    let out = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "sh",
            "-c",
            "command -v go && go version && go build -buildvcs=false -o hello . && ./hello && env",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stdout_and_stderr(&out));
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.starts_with("/nix/artifacts/mise/data/installs/"),
        "{out}"
    );
    assert!(out.contains("go1.24.0 linux/arm64"), "{out}");
    let root = fs::canonicalize(&proj).unwrap();
    for expected in [
        format!("GOCACHE={}/.cache/go", root.display()),
        "GOENV=off".to_owned(),
        "GOTOOLCHAIN=local".to_owned(),
    ] {
        assert!(out.lines().any(|l| l == expected), "{expected}: {out}");
    }
    assert!(!out.contains("MISE_"), "{out}");
    let node = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "sh",
            "-c",
            "node -p 'process.version + process.arch' && npm --version",
        ],
        &[],
    );
    assert_eq!(node.status.code(), Some(0), "{}", stdout_and_stderr(&node));
    let node = String::from_utf8_lossy(&node.stdout).into_owned();
    assert!(node.starts_with("v24.0.0arm64\n"), "{node}");
}

/// 4.7, pixi: the sample's locked Python and numpy, ordinary glibc binaries,
/// run in the guest, and `[activation] env` arrives without its script.
#[test]
fn real_libkrun_vm_pixi_sample_runs_python_and_numpy_e2e() {
    let name = "real_libkrun_vm_pixi_sample_runs_python_and_numpy_e2e";
    let Some((h, proj, up)) = vm_sample_attempt(
        name,
        "pixi-sample",
        &["check.py", "pixi.lock", "pixi.toml", "scripts/activate.sh"],
        "",
        |_| {},
    ) else {
        return;
    };
    let text = stdout_and_stderr(&up);
    assert_eq!(up.status.code(), Some(0), "{text}");
    assert!(
        text.contains("environment: pixi (artifact), store "),
        "{text}"
    );
    assert!(text.contains("the `[activation] scripts`"), "{text}");
    assert!(!proj.join(".pixi").exists());
    let out = h.run_in(
        &proj,
        &[
            "exec",
            "--",
            "sh",
            "-c",
            "command -v python && python -c 'import numpy, ssl, sqlite3; print(numpy.arange(4).sum())' && env",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stdout_and_stderr(&out));
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.starts_with("/nix/artifacts/pixi/.pixi/envs/default/bin/python\n6\n"),
        "{out}"
    );
    assert!(
        out.contains("SAMPLE_GREETING=hello from [activation].env"),
        "{out}"
    );
    let root = fs::canonicalize(&proj).unwrap();
    assert!(
        out.contains(&format!("PIXI_PROJECT_ROOT={}\n", root.display())),
        "{out}"
    );
    for absent in ["/bin/.", "PIXI_EXE", "DEVCROFT_SRC"] {
        assert!(!out.contains(absent), "{absent}: {out}");
    }
}

/// Brings up a sample that must start.
fn vm_sample_up(
    name: &str,
    sample_name: &str,
    files: &[&str],
    manifest_suffix: &str,
) -> Option<(TempHarness, PathBuf)> {
    let (h, proj, up) = vm_sample_attempt(name, sample_name, files, manifest_suffix, |_| {})?;
    assert_eq!(up.status.code(), Some(0), "{}", stdout_and_stderr(&up));
    Some((h, proj))
}

/// Runs `up --vm` on a copy of a sample's committed files, changed by `edit`,
/// or says why it was skipped.
fn vm_sample_attempt(
    name: &str,
    sample_name: &str,
    files: &[&str],
    manifest_suffix: &str,
    edit: impl Fn(&Path),
) -> Option<(TempHarness, PathBuf, std::process::Output)> {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let m = repo_root.join("experiments/microvm");
    let artifacts = [
        ("--helper", "libkrun/target/debug/devcroft-krun-spike"),
        ("--kernel", "artifacts/kernel-virtiofs/Image"),
        ("--initramfs", "artifacts/stage-b-store/initramfs.cpio"),
        ("--runtime", "artifacts/stage-b-store/runtime.img"),
        ("--prep-image", "artifacts/prep/prep.img"),
        ("--store-seed", "artifacts/prep/store.seed.img"),
    ]
    .map(|(flag, rel)| (flag, m.join(rel).to_str().unwrap().to_owned()));
    if !artifacts.iter().all(|(_, p)| Path::new(p).is_file()) {
        eprintln!("skipping {name}: artifacts absent");
        return None;
    }
    if std::env::var_os("DEVCROFT_E2E_NETWORK").is_none() {
        eprintln!(
            "skipping {name}: set DEVCROFT_E2E_NETWORK=1 (downloads from cache.nixos.org and crates.io)"
        );
        return None;
    }
    let mut h = TempHarness::new(sample_name);
    let proj = h.root.join(sample_name);
    let sample = repo_root.join("samples").join(sample_name);
    for file in ["devcroft.toml"].iter().chain(files) {
        fs::create_dir_all(proj.join(file).parent().unwrap()).unwrap();
        fs::copy(sample.join(file), proj.join(file)).unwrap();
    }
    let manifest = fs::read_to_string(proj.join("devcroft.toml")).unwrap();
    // The sandbox's own name, which the directory's need not match.
    h.sandbox_to_cleanup = manifest
        .lines()
        .find_map(|l| l.strip_prefix("name = \"")?.strip_suffix('"'))
        .map(Into::into);
    fs::write(
        proj.join("devcroft.toml"),
        format!("{manifest}{manifest_suffix}"),
    )
    .unwrap();
    edit(&proj);
    h.grant(&proj);

    let mut install = vec!["runtime", "bundle", "install", "--version", "sample-e2e-1"];
    for (flag, path) in &artifacts {
        install.extend([*flag, path.as_str()]);
    }
    let inst = h.run_in(&proj, &install, &[]);
    assert_eq!(inst.status.code(), Some(0), "{}", stdout_and_stderr(&inst));
    let up = h.run_in(&proj, &["up", "--vm"], &[]);
    eprintln!("{}", stdout_and_stderr(&up));
    Some((h, proj, up))
}

/// Builds the crate with the environment's own toolchain and runs the result.
fn vm_build_and_run_citytime(h: &TempHarness, proj: &Path, arg: &str) -> String {
    let sh = |script: &str| {
        let out = h.run_in(proj, &["exec", "--", "sh", "-c", script], &[]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "`{script}`: {}",
            stdout_and_stderr(&out)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    for tool in ["cargo", "rustc", "cc"] {
        let path = sh(&format!("command -v {tool}"));
        assert!(path.starts_with("/nix/store/"), "{tool}: {path}");
    }
    let started = std::time::Instant::now();
    sh("cargo build --locked");
    eprintln!("cargo build: {:.1}s", started.elapsed().as_secs_f64());
    let out = sh(&format!("./target/debug/citytime {arg}"));
    // The binary is a Linux one, on the host through the share.
    let elf = fs::read(proj.join("target/debug/citytime")).unwrap();
    assert_eq!(&elf[..4], b"\x7fELF");
    out
}

/// A flake that has no dev shell for the guest is refused by naming it. It has
/// no inputs, so the preparation downloads nothing.
#[test]
fn real_libkrun_vm_names_a_flake_without_a_linux_dev_shell_e2e() {
    let name = "real_libkrun_vm_names_a_flake_without_a_linux_dev_shell_e2e";
    let Some((_h, _proj, up)) = vm_sample_attempt(name, "nix-flake-sample", &[], "", |proj| {
        fs::write(
            proj.join("flake.nix"),
            "{ outputs = { self }: { devShells.aarch64-darwin.default = null; }; }\n",
        )
        .unwrap();
        fs::write(
            proj.join("flake.lock"),
            r#"{"nodes": {"root": {}}, "root": "root", "version": 7}"#,
        )
        .unwrap();
    }) else {
        return;
    };
    let text = stdout_and_stderr(&up);
    assert_eq!(up.status.code(), Some(3), "{text}");
    assert!(
        text.contains("flake.nix has no `devShells.aarch64-linux.default`"),
        "{text}"
    );
}
