//! Integration tests for `add-agent-packages` Task 3.3:
//! - Symlink-safe host-side merges into sandbox `HOME` via `OwnedDir` (`O_NOFOLLOW`,
//!   `O_EXCL`, `renameat`), preserving unrelated settings across restarts and refusing
//!   symlinked dirs/files and malformed JSON without modifying targets;
//! - Refusing symlinks at `<project>/.devcroft/<name>/home` at `up`;
//! - Credential collisions refused across `api-key` and `no-auth` modes (including
//!   broker entries differing only in `header` or only in `placeholder`), deduplication
//!   and single-shot key delivery when identical, and stripping provider/activation
//!   key values so only the broker placeholder reaches the sandbox;
//! - Starting the egress proxy from a cleared environment (`cmd.env_clear()`), verifying
//!   an unrelated host secret is absent from the live proxy process environment.

#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use rustls::RootCertStore;
use rustls::pki_types::PrivateKeyDer;
use sha2::{Digest, Sha256};

use devcroft::agent_package::abi::HostPlatform;
use devcroft::agent_package::catalog::Catalog;
use devcroft::agent_package::extract::ExtractLimits;
use devcroft::agent_package::fetch::FetchLimits;
use devcroft::agent_package::store::MaterializeOptions;
use devcroft::agent_package::{AgentCliFlags, CredentialCmdOptions, merge_json_in_sandbox_home};
use devcroft::config::{BrokerDecl, parse as parse_manifest};
use devcroft::keeper::protocol::{self, Frame, SpawnRequest};
use devcroft::lifecycle::{StatePaths, UpAgentOptions, UpError, UpOptions, down, read_meta, rm};
use devcroft::provider::{ProviderEntry, ProviderError, Resolution, ServiceSupport, Tier};
use devcroft::test_support::up_with_provider;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn scratch(tag: &str) -> PathBuf {
    let pid = std::process::id();
    let dir = PathBuf::from(format!("/tmp/dc33-{tag}-{pid}-{:x}", rand::random::<u32>()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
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

struct SandboxCleanup {
    name: String,
    dir: PathBuf,
}
impl Drop for SandboxCleanup {
    fn drop(&mut self) {
        let _ = down(&self.name);
        let _ = rm(&self.name);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct ChildKillGuard(libc::pid_t);
impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        // SAFETY: terminates the spawned proxy test process on scope exit.
        unsafe {
            libc::kill(self.0, libc::SIGTERM);
        }
    }
}

struct EnvProvider {
    env: BTreeMap<String, String>,
    activation: Option<String>,
}

impl ProviderEntry for EnvProvider {
    fn resolve(&self, _: &Path) -> Result<Resolution, ProviderError> {
        Ok(Resolution {
            env: self.env.clone(),
            unset: vec![],
            read_only_grants: vec![],
            activation_script: self.activation.clone(),
            services: ServiceSupport::Unsupported,
            ran_activation_hook: self.activation.is_some(),
        })
    }
    fn fingerprint(&self, _: &Path) -> Result<String, ProviderError> {
        Ok("task33-fp".into())
    }
    fn static_name(&self) -> &'static str {
        "nix"
    }
    fn tier(&self) -> Tier {
        Tier::Closure
    }
}

fn compile_stub(dir: &Path) -> Vec<u8> {
    let src = dir.join("stub.c");
    let out = dir.join("stub");
    std::fs::write(&src, "int main(void) { return 0; }\n").unwrap();
    let status = Command::new("cc")
        .args(["-O2", "-o"])
        .arg(&out)
        .arg(&src)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::read(&out).unwrap()
}

fn tar_gz_single(rel: &str, bytes: &[u8]) -> Vec<u8> {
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

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn exec_shell_cmd(sandbox_name: &str, shell: &str, project: &Path, script: &str) -> String {
    let paths = StatePaths::new(sandbox_name).unwrap();
    let mut stream = UnixStream::connect(&paths.socket).unwrap();
    protocol::write_frame(
        &mut stream,
        &Frame::Spawn(SpawnRequest {
            cmd: shell.to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            cwd: project.to_string_lossy().into_owned(),
            env: BTreeMap::new(),
            unset_env: Vec::new(),
            temp_env: Vec::new(),
            pty: None,
        }),
    )
    .unwrap();
    match protocol::read_frame(&mut stream).unwrap() {
        Frame::SpawnOk { .. } => {}
        Frame::SpawnErr { message } => panic!("keeper spawn failed: {message}"),
        other => panic!("unexpected frame: {other:?}"),
    }
    let mut out = Vec::new();
    loop {
        match protocol::read_frame(&mut stream).unwrap() {
            Frame::Stdout(b) | Frame::Stderr(b) => out.extend_from_slice(&b),
            Frame::Exit(_) => return String::from_utf8_lossy(&out).into_owned(),
            _ => {}
        }
    }
}

#[test]
fn owned_dir_home_merges_preserve_settings_and_refuse_symlinks_and_malformed_json() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }

    let root = scratch("homecfg");
    let home = root.join("h");
    let project = root.join("p");
    let host_canary_dir = root.join("host_canary_dir");
    let host_canary_file = root.join("host_canary.json");
    for d in [&home, &project, &host_canary_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(host_canary_dir.join("secret.txt"), "untouched-dir").unwrap();
    std::fs::write(&host_canary_file, r#"{"host":"untouched"}"#).unwrap();

    let _guard = EnvGuard::set(&[
        ("HOME", Some(&home)),
        (
            "DEVCROFT_KEEPER_EXE",
            Some(Path::new(env!("CARGO_BIN_EXE_devcroft"))),
        ),
    ]);

    let sbx_name = format!("hc33-{}", std::process::id());
    let _cleanup = SandboxCleanup {
        name: sbx_name.clone(),
        dir: root.clone(),
    };
    let manifest_toml = format!("[sandbox]\nname = \"{sbx_name}\"\n");
    std::fs::write(project.join("devcroft.toml"), &manifest_toml).unwrap();
    {
        let loaded = devcroft::config::load_verified_at(&project).unwrap();
        devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    }
    let (manifest, _) = parse_manifest(&manifest_toml).unwrap();
    let provider = EnvProvider {
        env: BTreeMap::new(),
        activation: None,
    };

    let artifact_dir = devcroft::services::artifact_dir(&project, &sbx_name);
    let sbx_home = artifact_dir.join("home");
    let cfg_dir = sbx_home.join(".fixture");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let settings_file = cfg_dir.join("settings.json");
    std::fs::write(
        &settings_file,
        "{\n  \"theme\": \"dark\",\n  \"loginToken\": \"keep-across-restart\"\n}\n",
    )
    .unwrap();

    let mut managed = BTreeMap::new();
    managed.insert(
        "managedEndpoint".to_string(),
        serde_json::json!("http://127.0.0.1:9999/broker0"),
    );
    merge_json_in_sandbox_home(&artifact_dir, ".fixture/settings.json", &managed)
        .expect("initial safe JSON merge should succeed");

    // Start, restart (`down` + `up`), and verify unrelated settings survive intact.
    up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: false,
            skip_hooks: true,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: None,
        },
        &provider,
    )
    .unwrap();
    down(&sbx_name).unwrap();
    up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: false,
            skip_hooks: true,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: None,
        },
        &provider,
    )
    .unwrap();
    merge_json_in_sandbox_home(&artifact_dir, ".fixture/settings.json", &managed).unwrap();
    let after: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&settings_file).unwrap()).unwrap();
    assert_eq!(after["theme"], "dark");
    assert_eq!(after["loginToken"], "keep-across-restart");
    assert_eq!(after["managedEndpoint"], "http://127.0.0.1:9999/broker0");
    down(&sbx_name).unwrap();

    // 1. Malformed JSON refused at layer `config` without replacing the file.
    std::fs::write(&settings_file, "{not valid json").unwrap();
    let err_bad_json =
        merge_json_in_sandbox_home(&artifact_dir, ".fixture/settings.json", &managed).unwrap_err();
    assert_eq!(err_bad_json.layer(), "config");
    assert_eq!(
        std::fs::read_to_string(&settings_file).unwrap(),
        "{not valid json"
    );

    // 2. Non-object JSON refused without replacing.
    std::fs::write(&settings_file, "[1, 2, 3]").unwrap();
    let err_arr =
        merge_json_in_sandbox_home(&artifact_dir, ".fixture/settings.json", &managed).unwrap_err();
    assert_eq!(err_arr.layer(), "config");
    assert_eq!(
        std::fs::read_to_string(&settings_file).unwrap(),
        "[1, 2, 3]"
    );

    // 3. Symlinked target file refused without modifying canary file or replacing the symlink.
    std::fs::remove_file(&settings_file).unwrap();
    symlink(&host_canary_file, &settings_file).unwrap();
    let err_file_link =
        merge_json_in_sandbox_home(&artifact_dir, ".fixture/settings.json", &managed).unwrap_err();
    assert_eq!(err_file_link.layer(), "config");
    assert!(
        std::fs::symlink_metadata(&settings_file)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_to_string(&host_canary_file).unwrap(),
        r#"{"host":"untouched"}"#
    );

    // 4. Directory in place of target file refused without replacing.
    std::fs::remove_file(&settings_file).unwrap();
    std::fs::create_dir_all(&settings_file).unwrap();
    let err_dir_target =
        merge_json_in_sandbox_home(&artifact_dir, ".fixture/settings.json", &managed).unwrap_err();
    assert_eq!(err_dir_target.layer(), "config");
    assert!(settings_file.is_dir());

    // 5. Symlinked subdirectory `.fixture` refused without touching host target directory.
    std::fs::remove_dir_all(&cfg_dir).unwrap();
    symlink(&host_canary_dir, &cfg_dir).unwrap();
    let err_dir_link =
        merge_json_in_sandbox_home(&artifact_dir, ".fixture/settings.json", &managed).unwrap_err();
    assert_eq!(err_dir_link.layer(), "config");
    assert_eq!(
        std::fs::read_to_string(host_canary_dir.join("secret.txt")).unwrap(),
        "untouched-dir"
    );

    // 6. Symlinked sandbox HOME `<artifact_dir>/home` refused at `up` (layer `config`).
    std::fs::remove_dir_all(&sbx_home).unwrap();
    symlink(&host_canary_dir, &sbx_home).unwrap();
    let err_up_home = up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: true,
            skip_hooks: true,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: None,
        },
        &provider,
    )
    .unwrap_err();
    match &err_up_home {
        UpError::Config(m) => assert!(m.contains("must be a real directory"), "{m}"),
        other => panic!("expected UpError::Config for symlinked HOME, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(host_canary_dir.join("secret.txt")).unwrap(),
        "untouched-dir"
    );
}

#[test]
fn credential_collisions_provider_activation_key_and_single_broker_delivery() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }

    let host = HostPlatform::current().unwrap();
    let root = scratch("credcol");
    let home = root.join("h");
    let xdg_config = root.join("c");
    let project = root.join("p");
    let cc_dir = root.join("cc");
    for d in [&home, &xdg_config, &project, &cc_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    let _guard = EnvGuard::set(&[
        ("HOME", Some(&home)),
        ("XDG_CONFIG_HOME", Some(&xdg_config)),
        (
            "DEVCROFT_KEEPER_EXE",
            Some(Path::new(env!("CARGO_BIN_EXE_devcroft"))),
        ),
        ("AGENT_FIXTURE_API_KEY", None),
    ]);

    let sbx_name = format!("cc33-{}", std::process::id());
    let _cleanup = SandboxCleanup {
        name: sbx_name.clone(),
        dir: root.clone(),
    };

    let stub_tar = tar_gz_single("bin/fixture-cred", &compile_stub(&cc_dir));
    let stub_sha = sha256_hex(&stub_tar);
    let (port, roots) = spawn_https_bytes(stub_tar);
    let os_ver = format!("{}.{}", host.os_version.major, host.os_version.minor);
    let libc_line = host
        .linux_libc
        .map(|l| format!("libc = \"{}\"", l.as_str()))
        .unwrap_or_default();

    let recipe_toml = format!(
        r#"schema_version = 1
name = "fixture-cred"
version = "1.0.0"
default_auth = "api-key"
state_paths = [".fixture-cred"]
hosts = ["api.cred33.example"]

[components]
c = "1.0.0"

[entrypoints]
interactive = ["bin/fixture-cred"]

[auth.api-key]
platforms = ["{plat}"]

[auth.api-key.broker]
host = "api.cred33.example"
header = "x-api-key"
env = "AGENT_FIXTURE_API_KEY"
endpoint_env = "AGENT_FIXTURE_BASE_URL"
placeholder = "devcroft-ph-{{}}"

[auth.no-auth]
platforms = ["{plat}"]

[[platforms.{plat}.artifacts]]
layout = "archive"
archive_format = "tar.gz"
url = "https://127.0.0.1:{port}/stub.tar.gz"
sha256 = "sha256:{stub_sha}"
arch = "{arch}"
min_os = "{os_ver}"
{libc_line}
"#,
        plat = host.platform_id,
        arch = host.arch.as_str()
    );
    let rdir = xdg_config.join("devcroft/agents");
    std::fs::create_dir_all(&rdir).unwrap();
    std::fs::write(rdir.join("fixture-cred.toml"), recipe_toml).unwrap();

    let count_file = root.join("cred_count");
    let secret = "sk-real-secret-33-must-never-leak";
    let cred_cmd = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        format!(
            "c=$(cat \"{}\" 2>/dev/null || echo 0); echo $((c + 1)) > \"{}\"; printf \"{secret}\\n\"",
            count_file.display(),
            count_file.display()
        ),
    ];

    let mut uc_base = devcroft::config::UserConfig {
        agent: Some(devcroft::config::AgentSelectionConfig {
            name: "fixture-cred".into(),
            version: None,
            auth: Some("api-key".into()),
            strip_runtime_env: vec![],
        }),
        ..Default::default()
    };
    uc_base
        .agent_credentials
        .insert("fixture-cred".into(), cred_cmd);
    let uc_with_cred_env = {
        let mut c = uc_base.clone();
        c.credentials = vec!["AGENT_FIXTURE_API_KEY".into()];
        c
    };

    let catalog = Catalog::load().unwrap();
    let mat_opts = MaterializeOptions {
        fetch_limits: FetchLimits::default(),
        extract_limits: ExtractLimits::default(),
        custom_roots: Some(roots),
        host: Some(host),
    };
    let cred_opts = CredentialCmdOptions {
        stdin_is_tty: false,
        ..CredentialCmdOptions::from_host()
    };
    let clean_manifest_toml =
        format!("[sandbox]\nname = \"{sbx_name}\"\n[network]\ndefault = \"deny\"\nallow = []\n");
    std::fs::write(project.join("devcroft.toml"), &clean_manifest_toml).unwrap();
    {
        let loaded = devcroft::config::load_verified_at(&project).unwrap();
        devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    }
    let (clean_manifest, _) = parse_manifest(&clean_manifest_toml).unwrap();

    let prov = EnvProvider {
        env: BTreeMap::from([("AGENT_FIXTURE_API_KEY".into(), "provider-bogus-key".into())]),
        activation: Some("export AGENT_FIXTURE_API_KEY=activation-bogus-key".into()),
    };

    // 1. Collision refusals in BOTH `api-key` and `no-auth`:
    for mode in ["api-key", "no-auth"] {
        let mode_flags = AgentCliFlags {
            agent_auth: Some(mode.into()),
            ..Default::default()
        };

        // 1a. manifest [env.vars]
        let m_vars_toml = format!(
            "[sandbox]\nname = \"{sbx_name}\"\n[env.vars]\nAGENT_FIXTURE_API_KEY = \"x\"\n"
        );
        std::fs::write(project.join("devcroft.toml"), &m_vars_toml).unwrap();
        {
            let loaded = devcroft::config::load_verified_at(&project).unwrap();
            devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
        }
        let m_vars = parse_manifest(&m_vars_toml).unwrap().0;
        assert!(matches!(
            up_with_provider(
                &m_vars,
                &project,
                &UpOptions {
                    recreate: false,
                    skip_hooks: true,
                    tools: None,
                    credentials: &[],
                    brokers: &[],
                    agent: Some(&UpAgentOptions {
                        flags: &mode_flags,
                        user_config: &uc_base,
                        catalog: &catalog,
                        cwd: &project,
                        manifest_sandbox_name: &sbx_name,
                        materialize_opts: mat_opts.clone(),
                        store: None,
                        credential_opts: Some(&cred_opts),
                    }),
                },
                &prov,
            ),
            Err(UpError::Config(_))
        ));

        // 1b. manifest [env] forward
        let m_fwd_toml = format!(
            "[sandbox]\nname = \"{sbx_name}\"\n[env]\nforward = [\"AGENT_FIXTURE_API_KEY\"]\n"
        );
        std::fs::write(project.join("devcroft.toml"), &m_fwd_toml).unwrap();
        {
            let loaded = devcroft::config::load_verified_at(&project).unwrap();
            devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
        }
        let m_fwd = parse_manifest(&m_fwd_toml).unwrap().0;
        assert!(matches!(
            up_with_provider(
                &m_fwd,
                &project,
                &UpOptions {
                    recreate: false,
                    skip_hooks: true,
                    tools: None,
                    credentials: &[],
                    brokers: &[],
                    agent: Some(&UpAgentOptions {
                        flags: &mode_flags,
                        user_config: &uc_base,
                        catalog: &catalog,
                        cwd: &project,
                        manifest_sandbox_name: &sbx_name,
                        materialize_opts: mat_opts.clone(),
                        store: None,
                        credential_opts: Some(&cred_opts),
                    }),
                },
                &prov,
            ),
            Err(UpError::Config(_))
        ));

        // 1c. user `[credentials] env`
        std::fs::write(project.join("devcroft.toml"), &clean_manifest_toml).unwrap();
        {
            let loaded = devcroft::config::load_verified_at(&project).unwrap();
            devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
        }
        assert!(matches!(
            up_with_provider(
                &clean_manifest,
                &project,
                &UpOptions {
                    recreate: false,
                    skip_hooks: true,
                    tools: None,
                    credentials: &uc_with_cred_env.credentials,
                    brokers: &[],
                    agent: Some(&UpAgentOptions {
                        flags: &mode_flags,
                        user_config: &uc_with_cred_env,
                        catalog: &catalog,
                        cwd: &project,
                        manifest_sandbox_name: &sbx_name,
                        materialize_opts: mat_opts.clone(),
                        store: None,
                        credential_opts: Some(&cred_opts),
                    }),
                },
                &prov,
            ),
            Err(UpError::Config(_))
        ));
    }

    // 1d. Broker differing only in header, differing only in placeholder, or colliding under `no-auth`
    let diff_header = BrokerDecl {
        host: "api.cred33.example".into(),
        header: "Authorization".into(),
        env: "AGENT_FIXTURE_API_KEY".into(),
        endpoint_env: "AGENT_FIXTURE_BASE_URL".into(),
        placeholder: Some("devcroft-ph-{}".into()),
    };
    let diff_placeholder = BrokerDecl {
        host: "api.cred33.example".into(),
        header: "x-api-key".into(),
        env: "AGENT_FIXTURE_API_KEY".into(),
        endpoint_env: "AGENT_FIXTURE_BASE_URL".into(),
        placeholder: Some("other-ph-{}".into()),
    };
    let identical_broker = BrokerDecl {
        host: "api.cred33.example".into(),
        header: "x-api-key".into(),
        env: "AGENT_FIXTURE_API_KEY".into(),
        endpoint_env: "AGENT_FIXTURE_BASE_URL".into(),
        placeholder: Some("devcroft-ph-{}".into()),
    };
    for (mode, bad_broker) in [
        ("api-key", &diff_header),
        ("api-key", &diff_placeholder),
        ("no-auth", &identical_broker),
    ] {
        let mode_flags = AgentCliFlags {
            agent_auth: Some(mode.into()),
            ..Default::default()
        };
        assert!(matches!(
            up_with_provider(
                &clean_manifest,
                &project,
                &UpOptions {
                    recreate: false,
                    skip_hooks: true,
                    tools: None,
                    credentials: &[],
                    brokers: std::slice::from_ref(bad_broker),
                    agent: Some(&UpAgentOptions {
                        flags: &mode_flags,
                        user_config: &uc_base,
                        catalog: &catalog,
                        cwd: &project,
                        manifest_sandbox_name: &sbx_name,
                        materialize_opts: mat_opts.clone(),
                        store: None,
                        credential_opts: Some(&cred_opts),
                    }),
                },
                &prov,
            ),
            Err(UpError::Config(_))
        ));
    }

    // 2. Successful `up` with IDENTICAL user broker + provider & activation setting `AGENT_FIXTURE_API_KEY`.
    let flags_default = AgentCliFlags::default();
    up_with_provider(
        &clean_manifest,
        &project,
        &UpOptions {
            recreate: false,
            skip_hooks: false,
            tools: None,
            credentials: &[],
            brokers: std::slice::from_ref(&identical_broker),
            agent: Some(&UpAgentOptions {
                flags: &flags_default,
                user_config: &uc_base,
                catalog: &catalog,
                cwd: &project,
                manifest_sandbox_name: &sbx_name,
                materialize_opts: mat_opts.clone(),
                store: None,
                credential_opts: Some(&cred_opts),
            }),
        },
        &prov,
    )
    .expect("identical broker should deduplicate and start");

    // Credential command ran ONCE per start; deduplicated to 1 broker route; real key stays out of disk files.
    assert_eq!(std::fs::read_to_string(&count_file).unwrap().trim(), "1");
    let paths = StatePaths::new(&sbx_name).unwrap();
    let meta = read_meta(&paths.meta).unwrap().unwrap();
    assert_eq!(meta.brokers.len(), 1);
    let proxy_port = meta.proxy_port.expect("proxy port recorded");
    let proxy_log = std::fs::read_to_string(&paths.proxy_log).unwrap();
    assert!(!proxy_log.contains(secret));
    assert!(
        !std::fs::read_to_string(&paths.meta)
            .unwrap()
            .contains(secret)
    );

    // Second `up` on healthy sandbox hits `AlreadyUp` without re-running credential command.
    up_with_provider(
        &clean_manifest,
        &project,
        &UpOptions {
            recreate: false,
            skip_hooks: false,
            tools: None,
            credentials: &[],
            brokers: std::slice::from_ref(&identical_broker),
            agent: Some(&UpAgentOptions {
                flags: &flags_default,
                user_config: &uc_base,
                catalog: &catalog,
                cwd: &project,
                manifest_sandbox_name: &sbx_name,
                materialize_opts: mat_opts,
                store: None,
                credential_opts: Some(&cred_opts),
            }),
        },
        &prov,
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&count_file).unwrap().trim(), "1");

    // Inside sandbox, AGENT_FIXTURE_API_KEY holds ONLY the placeholder (activation & provider bogus values stripped),
    // and AGENT_FIXTURE_BASE_URL points at the single `/broker0` route on `proxy_port`.
    let shell = meta.shell.unwrap();
    let got_key = exec_shell_cmd(
        &sbx_name,
        &shell,
        &project,
        r#"printf "%s|%s" "$AGENT_FIXTURE_API_KEY" "$AGENT_FIXTURE_BASE_URL""#,
    );
    let (ph, base_url) = got_key.split_once('|').expect("key|base_url");
    assert!(ph.starts_with("devcroft-ph-"), "got: {ph:?}");
    assert_ne!(ph, secret);
    assert_ne!(ph, "provider-bogus-key");
    assert_ne!(ph, "activation-bogus-key");
    assert_eq!(base_url, format!("http://127.0.0.1:{proxy_port}/broker0"));
}

#[test]
fn egress_proxy_starts_from_cleared_environment_without_host_secrets() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = scratch("proxyenv");
    let sock = root.join("proxy.sock");
    let log = root.join("proxy.log");

    let canary_key = "DEVCROFT_UNRELATED_HOST_SECRET";
    let canary_val = "canary-secret-33-must-not-leak";
    // SAFETY: `ENV_LOCK` held across env mutation.
    unsafe { std::env::set_var(canary_key, canary_val) };

    let (pid, port, _token) = devcroft::proxy::spawn_at(
        Path::new(env!("CARGO_BIN_EXE_devcroft")),
        &sock,
        &log,
        &["api.example.com".to_string()],
        &[],
        |_| Ok(()),
    )
    .expect("proxy spawn should succeed");
    let _kill = ChildKillGuard(pid);
    assert!(port > 0);

    // SAFETY: restore after spawning proxy child.
    unsafe { std::env::remove_var(canary_key) };

    #[cfg(target_os = "linux")]
    let environ_text = String::from_utf8_lossy(
        &std::fs::read(format!("/proc/{pid}/environ")).expect("read proxy /proc/<pid>/environ"),
    )
    .replace('\0', "\n");

    #[cfg(target_os = "macos")]
    let environ_text = {
        let out = Command::new("ps")
            .args(["eww", "-p", &pid.to_string()])
            .output()
            .expect("ps eww -p <proxy_pid>");
        assert!(out.status.success(), "ps eww failed");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    assert!(
        !environ_text.contains(canary_key) && !environ_text.contains(canary_val),
        "unrelated host secret leaked into egress proxy environment:\n{environ_text}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
