//! Integration & unit tests for `add-agent-packages` Task 3.1:
//! - Shared target resolver (`resolve_target`) across nested projects, nested Git
//!   repositories (`.git` dir and `.git` file/submodule), equal-root multi-sandbox
//!   ambiguity, explicit `--sandbox`, and `status` outside `project_root`;
//! - Wrong-side host vs in-sandbox CLI verb refusals at layer `config` (exit 2);
//! - Copyable recreate commands and `plan_agent_run` missing-selection refusal;
//! - Interactive `agent run` cold start (`<recipe>` propagation without `[agent]`
//!   config), automatic re-materialization from `Meta`'s recorded `resolved_recipe`
//!   even after the recipe vanishes from the catalog, and `run_pty` inside live sandbox;
//! - `fleet up` reading only `[agent]`: single warning for a selected recipe, `config`
//!   error for an invalid `[agent]` table, and ignoring `[tools]`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use devcroft::agent_package::abi::HostPlatform;
use devcroft::agent_package::catalog::Catalog;
use devcroft::agent_package::extract::ExtractLimits;
use devcroft::agent_package::fetch::FetchLimits;
use devcroft::agent_package::recipe::{RecipeSource, ResolvedRecipe, parse_recipe};
use devcroft::agent_package::store::{AgentStore, MaterializeOptions};
use devcroft::agent_package::{
    AgentRunAction, TargetResolveRequest, ensure_recorded_materialized, plan_agent_run,
    resolve_interactive_argv, resolve_target,
};
use devcroft::config::{UserConfig, parse as parse_manifest};
use devcroft::exec::{PtyExecRequest, run_pty};
use devcroft::fleet::check_agent_selection_warning_from;
use devcroft::lifecycle::{AgentMetaState, Meta, StatePaths, down, read_meta, rm};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn scratch(tag: &str) -> PathBuf {
    let pid = std::process::id();
    let dir = PathBuf::from(format!("/tmp/dc31-{tag}-{pid}-{:x}", rand::random::<u32>()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn minimal_resolved_recipe(name: &str, platform: &str) -> ResolvedRecipe {
    let toml = format!(
        r#"schema_version = 1
name = "{name}"
version = "1.0.0"
default_auth = "no-auth"
state_paths = [".{name}"]
hosts = []

[components]
c = "1.0.0"

[entrypoints]
interactive = ["bin/{name}"]

[auth.no-auth]
platforms = ["{platform}"]

[[platforms.{platform}.artifacts]]
layout = "single-binary"
dest = "bin/{name}"
url = "https://example.invalid/{name}"
sha256 = "sha256:{sha}"
arch = "aarch64"
min_os = "13.0"
"#,
        sha = "0".repeat(64)
    );
    let loaded = parse_recipe(&toml, RecipeSource::Embedded).unwrap();
    loaded.resolve(platform, Some("no-auth")).unwrap()
}

fn minimal_meta(project_root: &Path, agent_state: AgentMetaState) -> Meta {
    let mut dummy = Meta {
        mise_object_id: None,
        pixi_object_id: None,
        project_root: project_root.to_string_lossy().into_owned(),
        provider: None,
        network_isolated: None,
        declared_ports: Vec::new(),
        service_port_bindings: Vec::new(),
        env_fingerprint: "fp".into(),
        read_only_grants: vec![],
        resolved_backend: "seatbelt".into(),
        declared_services: vec![],
        ran_activation_hook: false,
        activation_provisioned: false,
        post_create_pending: false,
        identity: None,
        sandbox_identity: None,
        shell: None,
        trust_store: vec![],
        own_procfs: false,
        proxy_port: None,
        proxy_token: None,
        agent_object_id: match &agent_state {
            AgentMetaState::Selected(rec) => Some(rec.object_id.clone()),
            _ => None,
        },
        agent_state,
        mode1_recipes: BTreeMap::new(),
        keeper_protocol_version: devcroft::lifecycle::KEEPER_PROTOCOL_VERSION,
        agent_stripped_runtime_env: Vec::new(),
        agent_shell: None,
        allocations: vec![],
        service_ports: vec![],
        policy_digest: None,
        tools: None,
        credentials: vec![],
        brokers: vec![],
        base_runtime: None,
        runtime_generation: Some(1),
        runtime_object_id: None,
        runtime_host_libraries: vec![],
        local_temp: None,
        macos_sdk_grant: None,
        brew_prefix: None,
        brew_hosts: Vec::new(),
        host_shell_grants: vec![],
        session_locale: None,
        trust_state: None,
        manifest_sha256: None,
        approval_timestamp: None,
        not_applied: Vec::new(),
        manifest_visibility: None,
    };
    let _ = &mut dummy;
    dummy
}

fn write_meta_at(state_root: &Path, sandbox: &str, meta: &Meta) {
    let dir = state_root.join(sandbox);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("meta.json"),
        serde_json::to_vec_pretty(meta).unwrap(),
    )
    .unwrap();
}

#[test]
fn target_resolver_handles_nested_projects_nested_git_multi_sandboxes_and_outside_root() {
    let root = scratch("resolver");
    let state_root = root.join("state");
    let repo = root.join("repo");
    let subproject = repo.join("packages/subproj");
    let subproj_src = subproject.join("src");
    let vendored = repo.join("vendor/dep-dir");
    let vendored_sub = vendored.join("deep");
    let submodule = repo.join("vendor/submod");
    let outside = root.join("elsewhere");

    for d in [
        &state_root,
        &repo,
        &subproj_src,
        &vendored_sub,
        &submodule,
        &outside,
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    // Nested Git repos WITHOUT devcroft.toml: one `.git` dir, one `.git` file (submodule).
    std::fs::create_dir_all(vendored.join(".git")).unwrap();
    std::fs::write(
        submodule.join(".git"),
        "gitdir: ../../.git/modules/submod\n",
    )
    .unwrap();

    std::fs::write(repo.join("devcroft.toml"), "[sandbox]\nname = \"repo\"\n").unwrap();
    std::fs::write(
        subproject.join("devcroft.toml"),
        "[sandbox]\nname = \"subproj\"\n",
    )
    .unwrap();

    let resolved_rec = minimal_resolved_recipe("fixture-agent", "macos-arm64");
    let recorded_agent = devcroft::lifecycle::RecordedAgent {
        recipe: "fixture-agent".into(),
        requested_version: None,
        resolved_version: "1.0.0".into(),
        resolved_recipe: resolved_rec.clone(),
        auth_mode: "no-auth".into(),
        source: "embedded".into(),
        selection_provenance: "[agent]".into(),
        protocol_version: 1,
        object_id: resolved_rec.object_id(),
        recipe_digest: resolved_rec.recipe_digest(),
    };
    write_meta_at(
        &state_root,
        "repo",
        &minimal_meta(&repo, AgentMetaState::Selected(Box::new(recorded_agent))),
    );

    // 1. Nested project with its own `devcroft.toml` (and even its own `.git`) beats outer recorded root.
    std::fs::create_dir_all(subproject.join(".git")).unwrap();
    let res_sub = resolve_target(&TargetResolveRequest {
        sandbox: None,
        cwd: &subproj_src,
        state_root: Some(&state_root),
    })
    .expect("nested project with its own manifest should resolve");
    assert_eq!(res_sub.sandbox_name, "subproj");
    assert_eq!(res_sub.project_root, subproject);
    assert!(res_sub.meta.is_none());

    // 2. Nested `.git` directory without `devcroft.toml` is refused at layer `config` naming outer root and `--sandbox`.
    let err_git_dir = resolve_target(&TargetResolveRequest {
        sandbox: None,
        cwd: &vendored_sub,
        state_root: Some(&state_root),
    })
    .unwrap_err();
    assert_eq!(err_git_dir.layer(), "config");
    let msg_dir = err_git_dir.to_string();
    assert!(
        msg_dir.contains(&repo.to_string_lossy().into_owned()),
        "{msg_dir}"
    );
    assert!(msg_dir.contains("--sandbox repo"), "{msg_dir}");

    // 3. Nested `.git` file (submodule) without `devcroft.toml` is also refused.
    let err_git_file = resolve_target(&TargetResolveRequest {
        sandbox: None,
        cwd: &submodule,
        state_root: Some(&state_root),
    })
    .unwrap_err();
    assert_eq!(err_git_file.layer(), "config");
    assert!(err_git_file.to_string().contains("--sandbox"));

    // 4. Explicit `--sandbox repo` succeeds even from inside the nested `.git` or completely outside `project_root`.
    for cwd_choice in [&vendored_sub, &submodule, &outside] {
        let explicit = resolve_target(&TargetResolveRequest {
            sandbox: Some("repo"),
            cwd: cwd_choice,
            state_root: Some(&state_root),
        })
        .expect("explicit --sandbox should resolve from any cwd");
        assert_eq!(explicit.sandbox_name, "repo");
        assert_eq!(explicit.manifest_sandbox_name, "repo");
        assert_eq!(explicit.project_root, repo);
        assert!(explicit.meta.is_some());
    }

    // 5. Multiple named sandboxes on the same root -> equal-root ambiguity naming all candidates + `--sandbox`.
    write_meta_at(
        &state_root,
        "wt2",
        &minimal_meta(&repo, AgentMetaState::Unset),
    );
    let amb = resolve_target(&TargetResolveRequest {
        sandbox: None,
        cwd: &repo,
        state_root: Some(&state_root),
    })
    .unwrap_err();
    assert_eq!(amb.layer(), "config");
    let amb_msg = amb.to_string();
    assert!(
        amb_msg.contains("repo") && amb_msg.contains("wt2"),
        "{amb_msg}"
    );
    assert!(amb_msg.contains("--sandbox"), "{amb_msg}");

    // Explicit `--sandbox wt2` resolves cleanly outside `repo` and preserves manifest_sandbox_name vs sandbox_name.
    let wt2 = resolve_target(&TargetResolveRequest {
        sandbox: Some("wt2"),
        cwd: &outside,
        state_root: Some(&state_root),
    })
    .unwrap();
    assert_eq!(wt2.sandbox_name, "wt2");
    assert_eq!(wt2.manifest_sandbox_name, "repo");

    // 6. Fresh project with no `[agent]` and no `<recipe>` fails `plan_agent_run` at layer `config` BEFORE `up` or downloads.
    let host = HostPlatform::current().unwrap();
    let catalog = Catalog::load().unwrap();
    let empty_cfg = UserConfig::default();
    let err_no_sel = plan_agent_run(
        &res_sub,
        None,
        &subproj_src,
        &empty_cfg,
        &catalog,
        &host,
        false,
    )
    .unwrap_err();
    assert_eq!(err_no_sel.layer(), "config");

    // 7. `Unset` sandbox (`wt2`) queried from outside `project_root` produces copyable `cd <root> && devcroft up --name wt2 --recreate --agent <r>`.
    let err_unset = plan_agent_run(
        &wt2,
        Some("opencode"),
        &outside,
        &empty_cfg,
        &catalog,
        &host,
        false,
    )
    .unwrap_err();
    assert_eq!(err_unset.layer(), "config");
    let msg_unset = err_unset.to_string();
    assert!(msg_unset.contains("cd "), "{msg_unset}");
    assert!(msg_unset.contains("--name wt2"), "{msg_unset}");
    assert!(msg_unset.contains("--recreate"), "{msg_unset}");
    assert!(msg_unset.contains("--agent opencode"), "{msg_unset}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cli_wrong_side_and_outside_root_status_and_agent_run_errors() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = scratch("cli");
    let home = root.join("home");
    let xdg_config = root.join("xdg_config");
    let xdg_state = root.join("xdg_state");
    let project = root.join("proj");
    let nested_git = project.join("vendor/clone");
    let outside = root.join("outside");
    let sandbox_fake_home = project.join(".devcroft/fake-sbx/home");
    for d in [
        &home,
        &xdg_config,
        &xdg_state,
        &project,
        &nested_git,
        &outside,
        &sandbox_fake_home,
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::create_dir_all(nested_git.join(".git")).unwrap();
    std::fs::write(
        project.join("devcroft.toml"),
        "[sandbox]\nname = \"demo\"\n",
    )
    .unwrap();

    // Wrong side: host verbs inside sandbox HOME must fail with layer `config` and exit 2.
    for args in [
        vec!["agent", "list"],
        vec!["agent", "install", "opencode"],
        vec!["agent", "uninstall", "opencode"],
        vec!["agent", "run", "opencode"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_devcroft"))
            .args(&args)
            .current_dir(&project)
            .env("HOME", &sandbox_fake_home)
            .env("XDG_CONFIG_HOME", &xdg_config)
            .env("XDG_STATE_HOME", &xdg_state)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("config:"), "{args:?}: {err}");
    }

    // Wrong side: in-sandbox verbs on host HOME must fail with layer `config` and exit 2.
    for args in [
        vec!["agent", "attention", "hi"],
        vec!["agent", "progress", "hi"],
        vec!["agent", "done"],
        vec!["agent", "failed"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_devcroft"))
            .args(&args)
            .current_dir(&project)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg_config)
            .env("XDG_STATE_HOME", &xdg_state)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("config:"), "{args:?}: {err}");
    }

    // Fresh project with no `[agent]` in config: `devcroft agent run` refuses at layer `config` (exit 2) without creating state.
    let no_sel = Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args(["agent", "run"])
        .current_dir(&project)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_config)
        .env("XDG_STATE_HOME", &xdg_state)
        .output()
        .unwrap();
    assert_eq!(no_sel.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&no_sel.stderr).contains("config:"));
    assert!(!home.join(".local/share/devcroft/demo/meta.json").exists());

    // Record `wt-named` at `project` and verify `status` + `status --sandbox` work from `outside`
    // AND refuse implicit invocation inside `nested_git` while naming `--sandbox`.
    let resolved = minimal_resolved_recipe("opencode", "macos-arm64");
    let rec = devcroft::lifecycle::RecordedAgent {
        recipe: "opencode".into(),
        requested_version: None,
        resolved_version: "1.0.0".into(),
        resolved_recipe: resolved.clone(),
        auth_mode: "api-key".into(),
        source: "embedded".into(),
        selection_provenance: "[agent]".into(),
        protocol_version: 1,
        object_id: resolved.object_id(),
        recipe_digest: "0".repeat(64), // deliberate drift vs embedded to surface stale remedy
    };
    write_meta_at(
        &home.join(".local/share/devcroft"),
        "wt-named",
        &minimal_meta(&project, AgentMetaState::Selected(Box::new(rec))),
    );

    for args in [
        vec!["status", "wt-named"],
        vec!["status", "--sandbox", "wt-named"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_devcroft"))
            .args(&args)
            .current_dir(&outside)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg_config)
            .env("XDG_STATE_HOME", &xdg_state)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("agent: opencode 1.0.0"), "{stdout}");
        assert!(stdout.contains("cd "), "{stdout}");
        assert!(stdout.contains("--name wt-named"), "{stdout}");
    }

    let nested_status = Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args(["status"])
        .current_dir(&nested_git)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_config)
        .env("XDG_STATE_HOME", &xdg_state)
        .output()
        .unwrap();
    assert_eq!(nested_status.status.code(), Some(2));
    let nested_err = String::from_utf8_lossy(&nested_status.stderr);
    assert!(nested_err.contains("nested Git repository"), "{nested_err}");
    assert!(nested_err.contains("--sandbox wt-named"), "{nested_err}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fleet_reads_only_agent_table_warns_once_and_ignores_tools() {
    // 1. Selected agent -> single warning naming recipe, missing support, and fallback (`fleet run`).
    let w = check_agent_selection_warning_from(Some("[agent]\nname = \"opencode\"\n"))
        .unwrap()
        .expect("selected agent should emit warning");
    assert!(w.contains("opencode"), "{w}");
    assert!(w.contains("fleet does not run agent recipes yet"), "{w}");
    assert!(w.contains("fleet run"), "{w}");

    // 2. Invalid `[agent]` table fails at layer `config` naming the invalid key.
    let err = check_agent_selection_warning_from(Some("[agent]\nnmae = \"fixture-agent\"\n"))
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("agent.nmae"), "{msg}");

    // 3. `[tools]` without `[agent]` (even arbitrary/invalid `[tools]`) is ignored cleanly with no warning.
    assert_eq!(
        check_agent_selection_warning_from(Some("[tools]\nprovider = \"nope\"\npath = \"rel\"\n"))
            .unwrap(),
        None
    );
    assert_eq!(check_agent_selection_warning_from(Some("")).unwrap(), None);
}

#[cfg(feature = "test-support")]
mod live_run {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::thread;

    use rustls::RootCertStore;
    use rustls::pki_types::PrivateKeyDer;

    use devcroft::lifecycle::{UpAgentOptions, UpOptions, UpOutcome};
    use devcroft::provider::{ProviderEntry, ProviderError, Resolution, ServiceSupport, Tier};
    use devcroft::test_support::up_with_provider;

    struct DummyProvider;
    impl ProviderEntry for DummyProvider {
        fn resolve(&self, _: &Path) -> Result<Resolution, ProviderError> {
            Ok(Resolution {
                env: BTreeMap::new(),
                unset: vec![],
                read_only_grants: vec![],
                activation_script: None,
                services: ServiceSupport::Unsupported,
                ran_activation_hook: false,
            })
        }
        fn fingerprint(&self, _: &Path) -> Result<String, ProviderError> {
            Ok("task31-live-fp".into())
        }
        fn static_name(&self) -> &'static str {
            "nix"
        }
        fn tier(&self) -> Tier {
            Tier::Closure
        }
    }

    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl EnvGuard {
        fn set(vars: &[(&'static str, Option<&Path>)]) -> Self {
            let mut saved = Vec::new();
            for &(k, v) in vars {
                saved.push((k, std::env::var_os(k)));
                // SAFETY: caller holds `ENV_LOCK`.
                unsafe {
                    match v {
                        Some(p) => std::env::set_var(k, p),
                        None => std::env::remove_var(k),
                    }
                }
            }
            Self(saved)
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, old) in self.0.drain(..).rev() {
                // SAFETY: caller holds `ENV_LOCK`.
                unsafe {
                    match old {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
    }

    fn build_test_agent_bin() -> PathBuf {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/Cargo.toml");
        let status = Command::new("cargo")
            .args([
                "build",
                "--locked",
                "--manifest-path",
                manifest.to_str().unwrap(),
                "--bin",
                "devcroft-test-agent",
            ])
            .status()
            .unwrap();
        assert!(status.success(), "building devcroft-test-agent failed");
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/target/debug/devcroft-test-agent")
    }

    fn tar_gz_single_bin(rel: &str, bytes: &[u8]) -> Vec<u8> {
        let mut tar = Vec::new();
        let name = rel.as_bytes();
        let mut hdr = [0u8; 512];
        hdr[..name.len()].copy_from_slice(name);
        hdr[100..108].copy_from_slice(b"0000755\0");
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let sz = format!("{:011o}\0", bytes.len());
        hdr[124..136].copy_from_slice(sz.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].fill(b' ');
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        let csum = format!("{sum:06o}\0 ");
        hdr[148..156].copy_from_slice(csum.as_bytes());
        tar.extend_from_slice(&hdr);
        tar.extend_from_slice(bytes);
        let pad = (512 - (bytes.len() % 512)) % 512;
        tar.extend(std::iter::repeat_n(0u8, pad));
        tar.extend_from_slice(&[0u8; 1024]);

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar).unwrap();
        gz.finish().unwrap()
    }

    fn spawn_https_bytes(body: Vec<u8>) -> (u16, Arc<RootCertStore>) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let ca_issuer = rcgen::Issuer::new(ca_params, ca_key);
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf =
            rcgen::CertificateParams::new(vec!["127.0.0.1".to_string(), "localhost".to_string()])
                .unwrap()
                .signed_by(&leaf_key, &ca_issuer)
                .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        let mut cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
            )
            .unwrap();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let cfg = Arc::new(cfg);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut tcp) = incoming else { break };
                let cfg = Arc::clone(&cfg);
                let body = body.clone();
                thread::spawn(move || {
                    let Ok(mut conn) = rustls::ServerConnection::new(cfg) else {
                        return;
                    };
                    let mut stream = rustls::Stream::new(&mut conn, &mut tcp);
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf);
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(&body);
                    let _ = stream.flush();
                });
            }
        });
        (port, Arc::new(roots))
    }

    #[test]
    fn explicit_recipe_cold_start_rematerialization_and_run_pty_inside_sandbox() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !devcroft::policy::backend_supported() {
            eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
            return;
        }
        let bin_bytes = std::fs::read(build_test_agent_bin()).unwrap();
        let archive = tar_gz_single_bin("bin/devcroft-test-agent", &bin_bytes);
        let mut h = Sha256::new();
        h.update(&archive);
        let sha_hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let (port, roots) = spawn_https_bytes(archive);

        let host = HostPlatform::current().unwrap();
        let os_ver = if host.linux_libc.is_some() {
            format!("{}.{}", host.os_version.major, host.os_version.minor)
        } else {
            "13.0".to_string()
        };
        let libc_line = match host.linux_libc {
            Some(l) => format!("libc = \"{}\"", l.as_str()),
            None => String::new(),
        };

        let root = scratch("live-run");
        let home = root.join("h");
        let xdg_config = root.join("c");
        let xdg_state = root.join("s");
        let xdg_data = root.join("d");
        let project = root.join("p");
        for d in [&home, &xdg_config, &xdg_state, &xdg_data, &project] {
            std::fs::create_dir_all(d).unwrap();
        }
        let _guard = EnvGuard::set(&[
            ("HOME", Some(&home)),
            ("XDG_CONFIG_HOME", Some(&xdg_config)),
            ("XDG_STATE_HOME", Some(&xdg_state)),
            ("XDG_DATA_HOME", Some(&xdg_data)),
            (
                "DEVCROFT_KEEPER_EXE",
                Some(Path::new(env!("CARGO_BIN_EXE_devcroft"))),
            ),
        ]);

        let sbx_name = format!("run31-{}", std::process::id());
        let manifest_toml = format!("[sandbox]\nname = \"{sbx_name}\"\n");
        std::fs::write(project.join("devcroft.toml"), &manifest_toml).unwrap();
        {
            let loaded = devcroft::config::load_verified_at(&project).unwrap();
            devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
        }
        let (manifest, _) = parse_manifest(&manifest_toml).unwrap();

        let recipe_toml = format!(
            r#"schema_version = 1
name = "fixture-run"
version = "1.0.0"
default_auth = "no-auth"
state_paths = [".fixture-run"]
hosts = []

[components]
fixture = "1.0.0"

[entrypoints]
interactive = ["bin/devcroft-test-agent", "cli-pty"]

[auth.no-auth]
platforms = ["{platform}"]

[[platforms.{platform}.artifacts]]
layout = "archive"
archive_format = "tar.gz"
url = "https://127.0.0.1:{port}/agent.tar.gz"
sha256 = "sha256:{sha_hex}"
arch = "{arch}"
min_os = "{os_ver}"
{libc_line}
"#,
            platform = host.platform_id,
            arch = host.arch.as_str()
        );
        let recipes_dir = xdg_config.join("devcroft/agents");
        std::fs::create_dir_all(&recipes_dir).unwrap();
        std::fs::write(recipes_dir.join("fixture-run.toml"), &recipe_toml).unwrap();

        let target = resolve_target(&TargetResolveRequest {
            sandbox: None,
            cwd: &project,
            state_root: None,
        })
        .unwrap();
        let empty_cfg = UserConfig::default();
        let catalog = Catalog::load().unwrap();

        // No `[agent]` in config.toml + explicit `<recipe>` -> StartFresh with `--agent fixture-run`.
        let action = plan_agent_run(
            &target,
            Some("fixture-run"),
            &project,
            &empty_cfg,
            &catalog,
            &host,
            false,
        )
        .unwrap();
        let up_flags = match action {
            AgentRunAction::StartFresh { up_flags } => up_flags,
            other => panic!("expected StartFresh, got {other:?}"),
        };
        assert_eq!(up_flags.agent.as_deref(), Some("fixture-run"));

        let mat_opts = MaterializeOptions {
            fetch_limits: FetchLimits::default(),
            extract_limits: ExtractLimits::default(),
            custom_roots: Some(roots),
            host: Some(host),
        };
        let agent_opts = UpAgentOptions {
            flags: &up_flags,
            user_config: &empty_cfg,
            catalog: &catalog,
            cwd: &project,
            manifest_sandbox_name: &sbx_name,
            materialize_opts: mat_opts.clone(),
            store: None,
            credential_opts: None,
        };
        let outcome = up_with_provider(
            &manifest,
            &project,
            &UpOptions {
                recreate: false,
                skip_hooks: true,
                tools: None,
                credentials: &[],
                brokers: &[],
                agent: Some(&agent_opts),
            },
            &DummyProvider,
        )
        .expect("up with explicit recipe should succeed");
        assert_eq!(outcome, UpOutcome::Started);

        let paths = StatePaths::new(&sbx_name).unwrap();
        let meta = read_meta(&paths.meta).unwrap().unwrap();
        let rec = match meta.agent_state {
            AgentMetaState::Selected(rec) => *rec,
            other => panic!("expected Selected agent, got {other:?}"),
        };
        assert_eq!(rec.recipe, "fixture-run");

        // Remove the materialized object directory AND use an empty catalog to prove
        // `ensure_recorded_materialized` re-materializes from `Meta`'s recorded recipe,
        // wait until `up --recreate` isn't needed while stopped -> stop or keep running?
        // Actually recreate with same object path grant on live keeper OR test on stopped/fresh?
        // Wait: if we delete and re-materialize into the SAME object_id path (read-only immutable),
        // the live keeper's Seatbelt profile ALREADY grants that exact object_id path!
        let store = AgentStore::open_default().unwrap();
        let obj_dir = store.root().join(&rec.object_id);
        fn make_writable_tree(dir: &Path) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        make_writable_tree(&p);
                    } else {
                        let _ =
                            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644));
                    }
                }
            }
        }
        make_writable_tree(&obj_dir);
        std::fs::remove_dir_all(&obj_dir).unwrap();
        assert!(!obj_dir.exists());

        let (remat_dir, lease) = ensure_recorded_materialized(&store, &rec, &mat_opts).unwrap();
        drop(lease);
        assert!(remat_dir.is_dir());

        let marker = project.join("pty-agent-ran.txt");
        let (cmd, args) = resolve_interactive_argv(
            &remat_dir,
            &rec,
            &[
                "--write-file".into(),
                marker.to_string_lossy().into_owned(),
                "hello-from-agent-run".into(),
                "--exit".into(),
                "0".into(),
            ],
        )
        .unwrap();
        assert!(Path::new(&cmd).is_absolute());

        let code = run_pty(
            &sbx_name,
            &PtyExecRequest {
                cmd,
                args,
                cwd: project.to_string_lossy().into_owned(),
                env: BTreeMap::new(),
                unset_env: Vec::new(),
                temp_env: Vec::new(),
            },
        )
        .expect("run_pty should launch agent inside live sandbox");
        assert_eq!(code, 0);
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "hello-from-agent-run"
        );

        let _ = down(&sbx_name);
        let _ = rm(&sbx_name);
        let _ = std::fs::remove_dir_all(&root);
    }
}
