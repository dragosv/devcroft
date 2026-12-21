//! Integration tests for `add-agent-packages` Task 2.6:
//! - Agent preparation/downloads/header checks run at the `validate-before-recreate`
//!   boundary before stopping an existing healthy keeper or resolving the provider;
//! - Failed agent preparation (checksum, stall, missing key, `network.default = "allow"`,
//!   broker header/placeholder mismatch, ungranted dylib/shlib dependency) leaves the
//!   running sandbox healthy, keeps `Meta` and auth state untouched, and does not
//!   re-resolve the provider;
//! - Successful `up` with an empty manifest `network.allow = []`, recipe host, recipe
//!   `api-key` broker, `launch.env`, and `[agent.credentials.<recipe>] command` runs the
//!   credential command once, keeps the secret out of `Meta`/`policy.json`/logs, leaves
//!   provider fingerprint & grants identical to a bare non-agent run, starts the egress
//!   proxy, agrees across compilation / `policy --render` / `why` with `agent:<recipe>`
//!   and `baseline` origins, skips re-preparation on `AlreadyUp`, and clears
//!   `agent_object_id` under `--no-agent`.

#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rustls::RootCertStore;
use rustls::pki_types::PrivateKeyDer;
use sha2::{Digest, Sha256};

use devcroft::agent_package::abi::HostPlatform;
use devcroft::agent_package::catalog::Catalog;
use devcroft::agent_package::extract::ExtractLimits;
use devcroft::agent_package::fetch::FetchLimits;
use devcroft::agent_package::recipe::{CpuArch, RecipeSource, parse_recipe};
use devcroft::agent_package::store::MaterializeOptions;
use devcroft::agent_package::{AgentCliFlags, CredentialCmdOptions};
use devcroft::config::{BrokerDecl, UserConfig, load_user_config, parse};
use devcroft::lifecycle::{
    AgentMetaState, Health, StatePaths, UpAgentOptions, UpError, UpOptions, UpOutcome, down,
    health, read_meta, rm,
};
use devcroft::provider::{ProviderEntry, ProviderError, Resolution, ServiceSupport, Tier};
use devcroft::test_support::up_with_provider;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct CountingProvider {
    resolved: AtomicUsize,
}

impl CountingProvider {
    fn new() -> Self {
        Self {
            resolved: AtomicUsize::new(0),
        }
    }

    fn count(&self) -> usize {
        self.resolved.load(Ordering::SeqCst)
    }
}

impl ProviderEntry for CountingProvider {
    fn resolve(&self, _: &Path) -> Result<Resolution, ProviderError> {
        self.resolved.fetch_add(1, Ordering::SeqCst);
        Ok(Resolution {
            env: BTreeMap::new(),
            unset: Vec::new(),
            read_only_grants: Vec::new(),
            activation_script: None,
            services: ServiceSupport::Unsupported,
            ran_activation_hook: false,
        })
    }

    fn fingerprint(&self, _: &Path) -> Result<String, ProviderError> {
        Ok("agent-up-policy-fixture-fp".to_owned())
    }

    fn static_name(&self) -> &'static str {
        "nix"
    }

    fn tier(&self) -> Tier {
        Tier::Closure
    }
}

struct EnvGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    fn set(vars: &[(&'static str, Option<&Path>)]) -> Self {
        let mut saved = Vec::with_capacity(vars.len());
        for &(k, v) in vars {
            saved.push((k, std::env::var_os(k)));
            // SAFETY: caller holds `ENV_LOCK` across all test mutations in this file.
            unsafe {
                match v {
                    Some(p) => std::env::set_var(k, p),
                    None => std::env::remove_var(k),
                }
            }
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, old) in self.saved.drain(..).rev() {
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
    scratch: PathBuf,
}

impl Drop for SandboxCleanup {
    fn drop(&mut self) {
        let _ = down(&self.name);
        let _ = rm(&self.name);
        let _ = std::fs::remove_dir_all(&self.scratch);
    }
}

struct TlsFixture {
    roots: Arc<RootCertStore>,
    config: Arc<rustls::ServerConfig>,
}

fn tls_fixture() -> TlsFixture {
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

    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
        )
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    TlsFixture {
        roots: Arc::new(roots),
        config: Arc::new(config),
    }
}

#[derive(Clone)]
enum ServerBehavior {
    StallAfterHeaders,
    Bytes(Vec<u8>),
}

fn spawn_https_server(
    tls: &TlsFixture,
    handler: impl Fn(&str) -> ServerBehavior + Send + Sync + 'static,
) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Arc::clone(&tls.config);
    let handler = Arc::new(handler);

    thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut tcp) = incoming else { break };
            let cfg = Arc::clone(&config);
            let h = Arc::clone(&handler);
            thread::spawn(move || {
                let Ok(mut conn) = rustls::ServerConnection::new(cfg) else {
                    return;
                };
                let mut stream = rustls::Stream::new(&mut conn, &mut tcp);
                let mut req_buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut req_buf) else {
                    return;
                };
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let path = req_str
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                match h(path) {
                    ServerBehavior::StallAfterHeaders => {
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n",
                        );
                        let _ = stream.flush();
                        thread::sleep(Duration::from_secs(3));
                    }
                    ServerBehavior::Bytes(body) => {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                    }
                }
            });
        }
    });

    port
}

fn has_render_entry(text: &str, needle: &str, origin: &str) -> bool {
    text.lines()
        .any(|line| line.contains(needle) && line.contains(origin))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn host_compatible_executable_bytes(host: &HostPlatform) -> Vec<u8> {
    if host.linux_libc.is_none() {
        let cputype = match host.arch {
            CpuArch::Aarch64 => object::macho::CPU_TYPE_ARM64,
            CpuArch::X86_64 => object::macho::CPU_TYPE_X86_64,
        };
        let minos = 13u32 << 16; // 13.0 (major << 16 | minor)
        let cmdsize = 24u32;
        let mut b = Vec::with_capacity(32 + cmdsize as usize);
        b.extend_from_slice(&0xFEED_FACFu32.to_le_bytes());
        b.extend_from_slice(&cputype.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&2u32.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&cmdsize.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&object::macho::LC_BUILD_VERSION.to_le_bytes());
        b.extend_from_slice(&cmdsize.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&minos.to_le_bytes());
        b.extend_from_slice(&minos.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b
    } else {
        let e_machine = match host.arch {
            CpuArch::Aarch64 => object::elf::EM_AARCH64,
            CpuArch::X86_64 => object::elf::EM_X86_64,
        };
        let mut out = vec![0u8; 64];
        out[0..4].copy_from_slice(b"\x7fELF");
        out[4] = 2;
        out[5] = 1;
        out[6] = 1;
        out[16..18].copy_from_slice(&2u16.to_le_bytes());
        out[18..20].copy_from_slice(&e_machine.to_le_bytes());
        out[20..24].copy_from_slice(&1u32.to_le_bytes());
        out[52..54].copy_from_slice(&64u16.to_le_bytes());
        out
    }
}

/// Host-compatible Mach-O/ELF binary declaring an ungranted shared-library
/// dependency so `verify_object_headers` passes and
/// `verify_agent_executable_grants` fails at layer `config`.
fn ungranted_dep_executable_bytes(host: &HostPlatform) -> Vec<u8> {
    if host.linux_libc.is_none() {
        let cputype = match host.arch {
            CpuArch::Aarch64 => object::macho::CPU_TYPE_ARM64,
            CpuArch::X86_64 => object::macho::CPU_TYPE_X86_64,
        };
        let minos = 13u32 << 16; // 13.0 (major << 16 | minor)
        let build_cmdsize = 24u32;
        let dylib_path = b"/nix/store/fake/libfoo.dylib\0";
        let dylib_cmdsize = ((24 + dylib_path.len()).div_ceil(8) * 8) as u32;
        let sizeofcmds = build_cmdsize + dylib_cmdsize;

        let mut b = Vec::with_capacity(32 + sizeofcmds as usize);
        b.extend_from_slice(&0xFEED_FACFu32.to_le_bytes());
        b.extend_from_slice(&cputype.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&2u32.to_le_bytes());
        b.extend_from_slice(&2u32.to_le_bytes()); // ncmds = 2
        b.extend_from_slice(&sizeofcmds.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());

        // LC_BUILD_VERSION
        b.extend_from_slice(&object::macho::LC_BUILD_VERSION.to_le_bytes());
        b.extend_from_slice(&build_cmdsize.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&minos.to_le_bytes());
        b.extend_from_slice(&minos.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());

        // LC_LOAD_DYLIB (cmd = 0x0c)
        b.extend_from_slice(&object::macho::LC_LOAD_DYLIB.to_le_bytes());
        b.extend_from_slice(&dylib_cmdsize.to_le_bytes());
        b.extend_from_slice(&24u32.to_le_bytes()); // name offset
        b.extend_from_slice(&0u32.to_le_bytes()); // timestamp
        b.extend_from_slice(&0u32.to_le_bytes()); // current_version
        b.extend_from_slice(&0u32.to_le_bytes()); // compatibility_version
        b.extend_from_slice(dylib_path);
        while (b.len() - 32) < sizeofcmds as usize {
            b.push(0);
        }
        b
    } else {
        let e_machine = match host.arch {
            CpuArch::Aarch64 => object::elf::EM_AARCH64,
            CpuArch::X86_64 => object::elf::EM_X86_64,
        };
        let interp = b"/nix/store/fake/ld-linux.so.2\0";
        let phoff = 64u64;
        let phentsize = 56u16;
        let interp_off = phoff + u64::from(phentsize);
        let total = interp_off as usize + interp.len();
        let mut out = vec![0u8; total];
        out[0..4].copy_from_slice(b"\x7fELF");
        out[4] = 2;
        out[5] = 1;
        out[6] = 1;
        out[16..18].copy_from_slice(&2u16.to_le_bytes());
        out[18..20].copy_from_slice(&e_machine.to_le_bytes());
        out[20..24].copy_from_slice(&1u32.to_le_bytes());
        out[32..40].copy_from_slice(&phoff.to_le_bytes());
        out[52..54].copy_from_slice(&64u16.to_le_bytes());
        out[54..56].copy_from_slice(&phentsize.to_le_bytes());
        out[56..58].copy_from_slice(&1u16.to_le_bytes());

        // PT_INTERP program header
        let ph = &mut out[64..120];
        ph[0..4].copy_from_slice(&object::elf::PT_INTERP.to_le_bytes());
        ph[4..8].copy_from_slice(&4u32.to_le_bytes());
        ph[8..16].copy_from_slice(&interp_off.to_le_bytes());
        ph[32..40].copy_from_slice(&(interp.len() as u64).to_le_bytes());
        ph[40..48].copy_from_slice(&(interp.len() as u64).to_le_bytes());
        ph[48..56].copy_from_slice(&1u64.to_le_bytes());

        out[interp_off as usize..].copy_from_slice(interp);
        out
    }
}

fn write_tar_gz_bin_agent(bin_bytes: &[u8]) -> Vec<u8> {
    let mut tar = Vec::new();
    let name = b"bin/fixture-agent";
    let mut hdr = [0u8; 512];
    hdr[..name.len()].copy_from_slice(name);
    hdr[100..108].copy_from_slice(b"0000755\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let sz = format!("{:011o}\0", bin_bytes.len());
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
    tar.extend_from_slice(bin_bytes);
    let pad = (512 - (bin_bytes.len() % 512)) % 512;
    tar.extend(std::iter::repeat_n(0u8, pad));
    tar.extend_from_slice(&[0u8; 1024]);

    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    gz.finish().unwrap()
}

#[allow(clippy::too_many_arguments)] // one per recipe field the tests vary
fn make_recipe_toml(
    name: &str,
    version: &str,
    platform_id: &str,
    url: &str,
    sha256: &str,
    arch: CpuArch,
    linux_libc: Option<devcroft::agent_package::LinuxLibc>,
    os_version: &str,
) -> String {
    let libc_line = match linux_libc {
        Some(l) => format!("libc = \"{}\"", l.as_str()),
        None => String::new(),
    };
    format!(
        r#"schema_version = 1
name = "{name}"
version = "{version}"
default_auth = "api-key"
state_paths = [".fixture-agent"]
hosts = ["api.agent.example"]
reserved_env = []

[components]
fixture = "{version}"

[entrypoints]
interactive = ["bin/fixture-agent"]

[launch.env]
AGENT_FLAG = "1"

[auth.api-key]
platforms = ["{platform_id}"]

[auth.api-key.broker]
host = "api.agent.example"
header = "x-api-key"
env = "AGENT_FIXTURE_API_KEY"
endpoint_env = "AGENT_FIXTURE_BASE_URL"
placeholder = "devcroft-ph-{{}}"

[auth.no-auth]
platforms = ["{platform_id}"]

[auth.no-auth.state.{platform_id}]
paths = [".fixture-agent/auth.json"]

[[platforms.{platform_id}.artifacts]]
layout = "archive"
archive_format = "tar.gz"
url = "{url}"
sha256 = "sha256:{sha256}"
arch = "{arch}"
min_os = "{os_version}"
{libc_line}
"#,
        arch = arch.as_str(),
    )
}

fn setup_env_and_project(
    tag: &str,
) -> Option<(PathBuf, PathBuf, PathBuf, PathBuf, EnvGuard, SandboxCleanup)> {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return None;
    }
    let pid = std::process::id();
    let scratch = PathBuf::from(format!("/tmp/dcaup-{tag}-{pid}"));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).unwrap();
    let scratch = scratch.canonicalize().unwrap();

    let home = scratch.join("h");
    let xdg_config = scratch.join("c");
    let xdg_state = scratch.join("s");
    let xdg_data = scratch.join("d");
    let project = scratch.join("p");
    for d in [&home, &xdg_config, &xdg_state, &xdg_data, &project] {
        std::fs::create_dir_all(d).unwrap();
    }

    let env_guard = EnvGuard::set(&[
        ("HOME", Some(&home)),
        ("XDG_CONFIG_HOME", Some(&xdg_config)),
        ("XDG_STATE_HOME", Some(&xdg_state)),
        ("XDG_DATA_HOME", Some(&xdg_data)),
        (
            "DEVCROFT_KEEPER_EXE",
            Some(Path::new(env!("CARGO_BIN_EXE_devcroft"))),
        ),
        ("AGENT_FIXTURE_API_KEY", None),
    ]);

    let name = format!("aup-{tag}-{pid}");
    let cleanup = SandboxCleanup {
        name,
        scratch: scratch.clone(),
    };

    Some((scratch, home, xdg_config, project, env_guard, cleanup))
}

#[test]
fn failed_agent_preparation_before_teardown_keeps_running_sandbox() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some((_scratch, _home, xdg_config, project, _env_guard, cleanup)) =
        setup_env_and_project("fail")
    else {
        return;
    };
    let host = HostPlatform::current().unwrap();
    let tls = tls_fixture();

    let good_tar = write_tar_gz_bin_agent(&host_compatible_executable_bytes(&host));
    let good_sha = sha256_hex(&good_tar);
    let bad_sha = "0".repeat(64);
    let dep_tar = write_tar_gz_bin_agent(&ungranted_dep_executable_bytes(&host));
    let dep_sha = sha256_hex(&dep_tar);

    let port = spawn_https_server(&tls, move |path| match path {
        "/good.tar.gz" => ServerBehavior::Bytes(good_tar.clone()),
        "/dep.tar.gz" => ServerBehavior::Bytes(dep_tar.clone()),
        "/stall.tar.gz" => ServerBehavior::StallAfterHeaders,
        _ => ServerBehavior::Bytes(Vec::new()),
    });

    let os_ver = if host.linux_libc.is_some() {
        format!("{}.{}", host.os_version.major, host.os_version.minor)
    } else {
        "13.0".to_string()
    };

    let manifest_toml = format!(
        "[sandbox]\nname = \"{}\"\n\n[network]\ndefault = \"deny\"\nallow = []\n",
        cleanup.name
    );
    std::fs::write(project.join("devcroft.toml"), &manifest_toml).unwrap();
    {
        let loaded = devcroft::config::load_verified_at(&project).unwrap();
        devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    }
    let (manifest, _) = parse(&manifest_toml).unwrap();

    // Start a healthy baseline sandbox first (`no-auth` mode of good recipe)
    // and place an auth-state marker inside sandbox HOME so we can prove
    // failed `--drop-auth-state` preparation does not wipe it either.
    let recipes_dir = xdg_config.join("devcroft/agents");
    std::fs::create_dir_all(&recipes_dir).unwrap();
    let good_recipe_path = recipes_dir.join("fixture-agent.toml");
    std::fs::write(
        &good_recipe_path,
        make_recipe_toml(
            "fixture-agent",
            "1.0.0",
            &host.platform_id,
            &format!("https://127.0.0.1:{port}/good.tar.gz"),
            &good_sha,
            host.arch,
            host.linux_libc,
            &os_ver,
        ),
    )
    .unwrap();
    std::fs::write(
        xdg_config.join("devcroft/config.toml"),
        "[agent]\nname = \"fixture-agent\"\nauth = \"no-auth\"\n",
    )
    .unwrap();

    let mat_opts = MaterializeOptions {
        fetch_limits: FetchLimits {
            stall_timeout: Duration::from_millis(250),
            total_timeout: Duration::from_secs(5),
            ..FetchLimits::default()
        },
        extract_limits: ExtractLimits::default(),
        custom_roots: Some(tls.roots.clone()),
        host: Some(host.clone()),
    };

    let provider = CountingProvider::new();
    let user_cfg = load_user_config().unwrap();
    let catalog = Catalog::load().unwrap();
    let no_flags = AgentCliFlags::default();
    let agent_opts = UpAgentOptions {
        flags: &no_flags,
        user_config: &user_cfg,
        catalog: &catalog,
        cwd: &project,
        manifest_sandbox_name: &cleanup.name,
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
        &provider,
    )
    .expect("initial agent sandbox should start");
    assert_eq!(outcome, UpOutcome::Started);
    assert_eq!(provider.count(), 1);

    let paths = StatePaths::new(&cleanup.name).unwrap();
    let initial_pid = match health(&paths).unwrap() {
        Health::Healthy(pid) => pid,
        other => panic!("expected healthy sandbox, got {other:?}"),
    };
    let initial_meta = std::fs::read(&paths.meta).unwrap();
    let auth_marker = devcroft::services::artifact_dir(&project, &cleanup.name)
        .join("home/.fixture-agent/auth.json");
    std::fs::create_dir_all(auth_marker.parent().unwrap()).unwrap();
    std::fs::write(&auth_marker, b"{\"session\":\"keep-me\"}").unwrap();

    // Helper asserting that a failed `recreate` returns the expected UpError layer
    // and leaves keeper PID, Meta bytes, auth marker, and provider count untouched.
    let assert_preserved = |err: UpError, expected_layer: &str| {
        let actual_layer = match &err {
            UpError::Config(_) => "config",
            UpError::Provider(_) => "provider",
            UpError::Backend(_) => "backend",
            UpError::State(_) => "state",
            _ => "other",
        };
        assert_eq!(actual_layer, expected_layer, "unexpected error: {err}");
        assert_eq!(health(&paths).unwrap(), Health::Healthy(initial_pid));
        assert_eq!(std::fs::read(&paths.meta).unwrap(), initial_meta);
        assert_eq!(
            provider.count(),
            1,
            "provider should not re-resolve on pre-teardown failure"
        );
        assert!(
            auth_marker.exists(),
            "auth state marker must survive failed recreate"
        );
    };

    // Case 1: Bad SHA-256 checksum (layer `provider`). Wait until after `--drop-auth-state` too.
    let drop_flags = AgentCliFlags {
        agent_auth: Some("api-key".into()),
        drop_auth_state: true,
        ..AgentCliFlags::default()
    };
    let mut cfg_with_cred = user_cfg.clone();
    cfg_with_cred.agent_credentials.insert(
        "fixture-agent".into(),
        vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf 'sk-transient-26\\n'".into(),
        ],
    );
    let cred_opts = CredentialCmdOptions {
        stdin_is_tty: false,
        ..CredentialCmdOptions::from_host()
    };

    let bad_sha_catalog = {
        let loaded = parse_recipe(
            &make_recipe_toml(
                "fixture-agent",
                "1.0.1",
                &host.platform_id,
                &format!("https://127.0.0.1:{port}/good.tar.gz"),
                &bad_sha,
                host.arch,
                host.linux_libc,
                &os_ver,
            ),
            RecipeSource::User(good_recipe_path.clone()),
        )
        .unwrap();
        Catalog {
            recipes: vec![loaded],
        }
    };
    let upgrade_flags = AgentCliFlags {
        agent_upgrade: true,
        ..AgentCliFlags::default()
    };
    let err = up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: true,
            skip_hooks: true,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: Some(&UpAgentOptions {
                flags: &upgrade_flags,
                user_config: &cfg_with_cred,
                catalog: &bad_sha_catalog,
                cwd: &project,
                manifest_sandbox_name: &cleanup.name,
                materialize_opts: mat_opts.clone(),
                store: None,
                credential_opts: Some(&cred_opts),
            }),
        },
        &provider,
    )
    .unwrap_err();
    assert_preserved(err, "provider");

    // Case 2: Stalled HTTPS download (`provider` layer) even with `--drop-auth-state`
    // must leave existing keeper, Meta, and auth state intact.
    let stall_catalog = Catalog {
        recipes: vec![
            parse_recipe(
                &make_recipe_toml(
                    "fixture-agent",
                    "1.0.2",
                    &host.platform_id,
                    &format!("https://127.0.0.1:{port}/stall.tar.gz"),
                    &good_sha,
                    host.arch,
                    host.linux_libc,
                    &os_ver,
                ),
                RecipeSource::User(good_recipe_path.clone()),
            )
            .unwrap(),
        ],
    };
    let stall_flags = AgentCliFlags {
        agent_upgrade: true,
        agent_auth: Some("api-key".into()),
        drop_auth_state: true,
        ..AgentCliFlags::default()
    };
    let err = up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: true,
            skip_hooks: true,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: Some(&UpAgentOptions {
                flags: &stall_flags,
                user_config: &cfg_with_cred,
                catalog: &stall_catalog,
                cwd: &project,
                manifest_sandbox_name: &cleanup.name,
                materialize_opts: mat_opts.clone(),
                store: None,
                credential_opts: Some(&cred_opts),
            }),
        },
        &provider,
    )
    .unwrap_err();
    assert_preserved(err, "provider");

    // Case 3: Missing API key (`config` layer).
    let err = up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: true,
            skip_hooks: true,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: Some(&UpAgentOptions {
                flags: &drop_flags,
                user_config: &user_cfg,
                catalog: &catalog,
                cwd: &project,
                manifest_sandbox_name: &cleanup.name,
                materialize_opts: mat_opts.clone(),
                store: None,
                credential_opts: Some(&cred_opts),
            }),
        },
        &provider,
    )
    .unwrap_err();
    assert_preserved(err, "config");

    // Case 4: `network.default = "allow"` with `api-key` auth (`config` layer).
    let orig_manifest_bytes = std::fs::read(project.join("devcroft.toml")).unwrap();
    let allow_toml = format!(
        "[sandbox]\nname = \"{}\"\n[network]\ndefault = \"allow\"\n",
        cleanup.name
    );
    std::fs::write(project.join("devcroft.toml"), &allow_toml).unwrap();
    {
        let loaded = devcroft::config::load_verified_at(&project).unwrap();
        devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    }
    let (allow_manifest, _) = parse(&allow_toml).unwrap();
    let err = up_with_provider(
        &allow_manifest,
        &project,
        &UpOptions {
            recreate: true,
            skip_hooks: true,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: Some(&UpAgentOptions {
                flags: &drop_flags,
                user_config: &cfg_with_cred,
                catalog: &catalog,
                cwd: &project,
                manifest_sandbox_name: &cleanup.name,
                materialize_opts: mat_opts.clone(),
                store: None,
                credential_opts: Some(&cred_opts),
            }),
        },
        &provider,
    )
    .unwrap_err();
    assert_preserved(err, "config");
    std::fs::write(project.join("devcroft.toml"), &orig_manifest_bytes).unwrap();
    {
        let loaded = devcroft::config::load_verified_at(&project).unwrap();
        devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    }

    // Case 5: User `[[credentials.broker]]` mismatch on header or placeholder (`config` layer).
    for mismatched in [
        BrokerDecl {
            host: "api.agent.example".into(),
            header: "Authorization".into(),
            env: "AGENT_FIXTURE_API_KEY".into(),
            endpoint_env: "AGENT_FIXTURE_BASE_URL".into(),
            placeholder: Some("devcroft-ph-{}".into()),
        },
        BrokerDecl {
            host: "api.agent.example".into(),
            header: "x-api-key".into(),
            env: "AGENT_FIXTURE_API_KEY".into(),
            endpoint_env: "AGENT_FIXTURE_BASE_URL".into(),
            placeholder: Some("other-ph-{}".into()),
        },
    ] {
        let err = up_with_provider(
            &manifest,
            &project,
            &UpOptions {
                recreate: true,
                skip_hooks: true,
                tools: None,
                credentials: &[],
                brokers: &[mismatched],
                agent: Some(&UpAgentOptions {
                    flags: &drop_flags,
                    user_config: &cfg_with_cred,
                    catalog: &catalog,
                    cwd: &project,
                    manifest_sandbox_name: &cleanup.name,
                    materialize_opts: mat_opts.clone(),
                    store: None,
                    credential_opts: Some(&cred_opts),
                }),
            },
            &provider,
        )
        .unwrap_err();
        assert_preserved(err, "config");
    }

    // Case 6: Ungranted shared library dependency in binary (`config` layer).
    let dep_catalog = Catalog {
        recipes: vec![
            parse_recipe(
                &make_recipe_toml(
                    "fixture-agent",
                    "1.0.3",
                    &host.platform_id,
                    &format!("https://127.0.0.1:{port}/dep.tar.gz"),
                    &dep_sha,
                    host.arch,
                    host.linux_libc,
                    &os_ver,
                ),
                RecipeSource::User(good_recipe_path.clone()),
            )
            .unwrap(),
        ],
    };
    let dep_flags = AgentCliFlags {
        agent_upgrade: true,
        agent_auth: Some("api-key".into()),
        drop_auth_state: true,
        ..AgentCliFlags::default()
    };
    let err = up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: true,
            skip_hooks: true,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: Some(&UpAgentOptions {
                flags: &dep_flags,
                user_config: &cfg_with_cred,
                catalog: &dep_catalog,
                cwd: &project,
                manifest_sandbox_name: &cleanup.name,
                materialize_opts: mat_opts,
                store: None,
                credential_opts: Some(&cred_opts),
            }),
        },
        &provider,
    )
    .unwrap_err();
    assert_preserved(err, "config");
}

#[test]
fn empty_allowlist_agent_up_composes_one_policy_and_runs_credential_cmd_once() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some((scratch, home, xdg_config, project, _env_guard, cleanup)) =
        setup_env_and_project("e2e")
    else {
        return;
    };
    let host = HostPlatform::current().unwrap();
    let tls = tls_fixture();
    let good_tar = write_tar_gz_bin_agent(&host_compatible_executable_bytes(&host));
    let good_sha = sha256_hex(&good_tar);
    let port = spawn_https_server(&tls, move |path| match path {
        "/good.tar.gz" => ServerBehavior::Bytes(good_tar.clone()),
        _ => ServerBehavior::Bytes(Vec::new()),
    });
    let os_ver = if host.linux_libc.is_some() {
        format!("{}.{}", host.os_version.major, host.os_version.minor)
    } else {
        "13.0".to_string()
    };

    let manifest_toml = format!(
        "[sandbox]\nname = \"{}\"\n\n[network]\ndefault = \"deny\"\nallow = []\n",
        cleanup.name
    );
    std::fs::write(project.join("devcroft.toml"), &manifest_toml).unwrap();
    {
        let loaded = devcroft::config::load_verified_at(&project).unwrap();
        devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    }
    let (manifest, _) = parse(&manifest_toml).unwrap();

    // Configure fixture agent + credential command counting invocations.
    let recipes_dir = xdg_config.join("devcroft/agents");
    std::fs::create_dir_all(&recipes_dir).unwrap();
    std::fs::write(
        recipes_dir.join("fixture-agent.toml"),
        make_recipe_toml(
            "fixture-agent",
            "1.0.0",
            &host.platform_id,
            &format!("https://127.0.0.1:{port}/good.tar.gz"),
            &good_sha,
            host.arch,
            host.linux_libc,
            &os_ver,
        ),
    )
    .unwrap();

    let cred_count_file = scratch.join("cred_cmd_count");
    let secret_token = "sk-fixture-agent-secret-26-never-serialize";
    let cred_cmd = format!(
        "c=$(cat \"{f}\" 2>/dev/null || echo 0); echo $((c + 1)) > \"{f}\"; printf \"{secret}\\n\"",
        f = cred_count_file.display(),
        secret = secret_token
    );
    let user_cfg_toml = format!(
        "[agent]\nname = \"fixture-agent\"\nauth = \"api-key\"\n\n\
         [agent.credentials.fixture-agent]\ncommand = [\"/bin/sh\", \"-c\", {cmd:?}]\n",
        cmd = cred_cmd
    );
    std::fs::write(xdg_config.join("devcroft/config.toml"), &user_cfg_toml).unwrap();

    // Before any sandbox `Meta` exists (`Fidelity::NoSandbox`), `policy --render`
    // predicts `agent:fixture-agent` + `credential:broker` read-only without invoking the
    // credential command.
    let pre_render = Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args(["policy", "--render"])
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(
        !cred_count_file.exists(),
        "policy --render must never invoke the credential command"
    );
    let pre_stdout = String::from_utf8_lossy(&pre_render.stdout);
    assert!(
        has_render_entry(&pre_stdout, "api.agent.example", "agent:fixture-agent"),
        "pre-up policy --render missing agent host:\n{pre_stdout}\nstderr:{}",
        String::from_utf8_lossy(&pre_render.stderr)
    );
    assert!(has_render_entry(
        &pre_stdout,
        "AGENT_FLAG (agent only)",
        "agent:fixture-agent"
    ));
    assert!(has_render_entry(
        &pre_stdout,
        "api.agent.example",
        "credential:broker"
    ));

    // Baseline non-agent run first to capture exact provider fingerprint & grants.
    let provider = CountingProvider::new();
    let bare_outcome = up_with_provider(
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
    .expect("bare non-agent up should succeed");
    assert_eq!(bare_outcome, UpOutcome::Started);

    let paths = StatePaths::new(&cleanup.name).unwrap();
    let bare_meta = read_meta(&paths.meta).unwrap().unwrap();
    assert_eq!(bare_meta.proxy_port, None);
    down(&cleanup.name).unwrap();

    let mat_opts = MaterializeOptions {
        fetch_limits: FetchLimits::default(),
        extract_limits: ExtractLimits::default(),
        custom_roots: Some(tls.roots.clone()),
        host: Some(host),
    };
    let user_cfg: UserConfig = load_user_config().unwrap();
    let catalog = Catalog::load().unwrap();
    let flags = AgentCliFlags::default();
    let cred_opts = CredentialCmdOptions {
        stdin_is_tty: false,
        ..CredentialCmdOptions::from_host()
    };
    let agent_opts = UpAgentOptions {
        flags: &flags,
        user_config: &user_cfg,
        catalog: &catalog,
        cwd: &project,
        manifest_sandbox_name: &cleanup.name,
        materialize_opts: mat_opts,
        store: None,
        credential_opts: Some(&cred_opts),
    };

    let outcome = up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: true,
            skip_hooks: true,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: Some(&agent_opts),
        },
        &provider,
    )
    .expect("agent up with empty network.allow should succeed");
    assert_eq!(outcome, UpOutcome::Recreated);

    // 1. Credential command ran ONCE; secret is absent from Meta, policy artifact, and keeper log.
    let count_str = std::fs::read_to_string(&cred_count_file).unwrap();
    assert_eq!(
        count_str.trim(),
        "1",
        "credential command must run once on up"
    );

    let meta_json = std::fs::read_to_string(&paths.meta).unwrap();
    assert!(!meta_json.contains(secret_token));
    let policy_path = devcroft::services::policy_artifact(&project, &cleanup.name);
    let policy_json = std::fs::read_to_string(&policy_path).unwrap();
    assert!(!policy_json.contains(secret_token));
    if paths.log.exists() {
        let log_text = std::fs::read_to_string(&paths.log).unwrap();
        assert!(!log_text.contains(secret_token));
    }

    // 2. Provider fingerprint & grants stayed identical; egress proxy started.
    let agent_meta = read_meta(&paths.meta).unwrap().unwrap();
    assert_eq!(agent_meta.env_fingerprint, bare_meta.env_fingerprint);
    assert_eq!(agent_meta.read_only_grants, bare_meta.read_only_grants);
    assert!(agent_meta.proxy_port.is_some());
    let obj_id = agent_meta
        .agent_object_id
        .clone()
        .expect("agent_object_id recorded");

    // 3. `policy --render` & `why` CLI share the same final policy with origin labels and baseline denials.
    let render_out = Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args(["policy", "--render"])
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(
        render_out.status.success(),
        "policy --render failed: {}",
        String::from_utf8_lossy(&render_out.stderr)
    );
    let render_text = String::from_utf8_lossy(&render_out.stdout);
    let obj_content = home
        .join(".local/share/devcroft-artifacts/agents")
        .join(&obj_id)
        .join("content");
    let sandbox_home = devcroft::services::artifact_dir(&project, &cleanup.name).join("home");
    assert!(
        has_render_entry(
            &render_text,
            &obj_content.to_string_lossy(),
            "agent:fixture-agent"
        ),
        "render missing agent object:\n{render_text}"
    );
    assert!(
        has_render_entry(
            &render_text,
            &sandbox_home.to_string_lossy(),
            "agent:fixture-agent"
        ),
        "render missing sandbox home:\n{render_text}"
    );
    assert!(has_render_entry(
        &render_text,
        "api.agent.example",
        "agent:fixture-agent"
    ));
    assert!(has_render_entry(
        &render_text,
        "AGENT_FLAG (agent only)",
        "agent:fixture-agent"
    ));
    assert!(has_render_entry(
        &render_text,
        "api.agent.example",
        "credential:broker"
    ));

    let obj_bin = obj_content.join("bin/fixture-agent");
    let why_bin = Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args(["why", "--path", &obj_bin.to_string_lossy(), "--op", "read"])
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(
        why_bin.status.success(),
        "why bin failed: stdout={} stderr={}",
        String::from_utf8_lossy(&why_bin.stdout),
        String::from_utf8_lossy(&why_bin.stderr)
    );
    let why_bin_text = String::from_utf8_lossy(&why_bin.stdout);
    assert!(
        why_bin_text.contains("ALLOWED") && why_bin_text.contains("agent:fixture-agent"),
        "{why_bin_text}"
    );

    let home_file = sandbox_home.join(".fixture-agent/config.json");
    let why_home = Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args([
            "why",
            "--path",
            &home_file.to_string_lossy(),
            "--op",
            "write",
        ])
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(
        why_home.status.success(),
        "why home failed: stdout={} stderr={}",
        String::from_utf8_lossy(&why_home.stdout),
        String::from_utf8_lossy(&why_home.stderr)
    );
    let why_home_text = String::from_utf8_lossy(&why_home.stdout);
    assert!(
        why_home_text.contains("ALLOWED") && why_home_text.contains("agent:fixture-agent"),
        "{why_home_text}"
    );

    let why_ssh = Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args(["why", "--path", "~/.ssh/id_rsa", "--op", "read"])
        .current_dir(&project)
        .output()
        .unwrap();
    let why_ssh_text = String::from_utf8_lossy(&why_ssh.stdout);
    assert!(
        why_ssh_text.contains("DENIED") && why_ssh_text.contains("baseline"),
        "{why_ssh_text}"
    );

    let why_allowed_host = Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args(["why", "--host", "api.agent.example"])
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(why_allowed_host.status.success());
    let why_allowed_host_text = String::from_utf8_lossy(&why_allowed_host.stdout);
    assert!(
        why_allowed_host_text.contains("ALLOWED")
            && why_allowed_host_text.contains("agent:fixture-agent"),
        "{why_allowed_host_text}"
    );

    let why_denied_host = Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args(["why", "--host", "unallowed.example"])
        .current_dir(&project)
        .output()
        .unwrap();
    let why_denied_host_text = String::from_utf8_lossy(&why_denied_host.stdout);
    assert!(
        why_denied_host_text.contains("DENIED")
            && why_denied_host_text.contains("manifest:network.default"),
        "{why_denied_host_text}"
    );

    // 4. Plain `up` hits `AlreadyUp` and does NOT re-run the credential command.
    let again = up_with_provider(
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
        &provider,
    )
    .expect("plain up on healthy agent sandbox should return AlreadyUp");
    assert_eq!(again, UpOutcome::AlreadyUp);
    assert_eq!(
        std::fs::read_to_string(&cred_count_file).unwrap().trim(),
        "1",
        "AlreadyUp must not re-run the credential command"
    );

    // 5. `--recreate --no-agent` clears `agent_object_id` and records `Disabled`.
    let no_agent_flags = AgentCliFlags {
        no_agent: true,
        ..AgentCliFlags::default()
    };
    let disabled_outcome = up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: true,
            skip_hooks: true,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: Some(&UpAgentOptions {
                flags: &no_agent_flags,
                user_config: &user_cfg,
                catalog: &catalog,
                cwd: &project,
                manifest_sandbox_name: &cleanup.name,
                materialize_opts: MaterializeOptions::default(),
                store: None,
                credential_opts: None,
            }),
        },
        &provider,
    )
    .expect("recreate --no-agent should succeed");
    assert_eq!(disabled_outcome, UpOutcome::Recreated);
    let disabled_meta = read_meta(&paths.meta).unwrap().unwrap();
    assert_eq!(disabled_meta.agent_state, AgentMetaState::Disabled);
    assert_eq!(disabled_meta.agent_object_id, None);
    assert_eq!(disabled_meta.proxy_port, None);
    assert_eq!(
        disabled_meta
            .mode1_recipes
            .get("fixture-agent")
            .map(Vec::as_slice),
        Some(&[".fixture-agent".to_string()][..]),
        "mode1_recipes should retain state_paths after --no-agent"
    );
}

/// A hardened, certificate-signed Mach-O (`CS_RUNTIME`, a CMS blob) whose
/// signature devcroft's signer can replace; the same synthetic layout as
/// `tests/agent_packages.rs`.
fn hardened_vendor_macho(host: &HostPlatform) -> Vec<u8> {
    let cputype = match host.arch {
        CpuArch::Aarch64 => object::macho::CPU_TYPE_ARM64,
        CpuArch::X86_64 => object::macho::CPU_TYPE_X86_64,
    };
    let (code_limit, region) = (4096usize, 4096usize);
    let mut b = vec![0u8; code_limit];
    let le = |b: &mut Vec<u8>, at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    le(&mut b, 0, 0xFEED_FACF);
    le(&mut b, 4, cputype);
    le(&mut b, 12, 2); // MH_EXECUTE
    le(&mut b, 16, 3); // ncmds
    le(&mut b, 20, 24 + 16 + 72); // sizeofcmds
    le(&mut b, 32, object::macho::LC_BUILD_VERSION);
    le(&mut b, 36, 24);
    le(&mut b, 40, 1); // platform macOS
    le(&mut b, 44, 13 << 16);
    le(&mut b, 48, 13 << 16);
    le(&mut b, 56, 0x1d); // LC_CODE_SIGNATURE
    le(&mut b, 60, 16);
    le(&mut b, 64, code_limit as u32);
    le(&mut b, 68, region as u32);
    le(&mut b, 72, 0x19); // LC_SEGMENT_64 __TEXT over the code
    le(&mut b, 76, 72);
    b[80..86].copy_from_slice(b"__TEXT");
    b[120..128].copy_from_slice(&(code_limit as u64).to_le_bytes()); // filesize
    for (i, byte) in b.iter_mut().enumerate().skip(144) {
        *byte = (i % 241) as u8;
    }
    let be = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_be_bytes());
    let ident = b"vendor.agent\0";
    let mut cd = Vec::new();
    let cd_len = 88 + ident.len() + 32;
    for x in [
        0xfade_0c02,
        cd_len as u32,
        0x2_0400,
        0x1_0000, // CS_RUNTIME, no CS_ADHOC: certificate-signed
        (88 + ident.len()) as u32,
        88,
        0,
        1,
        code_limit as u32,
    ] {
        be(&mut cd, x);
    }
    cd.extend_from_slice(&[32, 2, 0, 12]);
    cd.resize(88, 0);
    cd.extend_from_slice(ident);
    cd.extend_from_slice(&[0u8; 32]);
    let cms = 108usize;
    let mut sig = Vec::new();
    for x in [0xfade_0cc0, (28 + cd_len + cms) as u32, 2, 0, 28, 0x1_0000] {
        be(&mut sig, x);
    }
    be(&mut sig, (28 + cd_len) as u32);
    sig.extend_from_slice(&cd);
    be(&mut sig, 0xfade_0b01);
    be(&mut sig, cms as u32);
    sig.resize(sig.len() + cms - 8, 0x5a);
    sig.resize(region, 0);
    b.extend_from_slice(&sig);
    b
}

/// `add-agent-adhoc-resign` D6: `up` prints the re-sign disclosure once
/// when it starts the sandbox, once when the sandbox was already up, and
/// never when it fails. Before the fix the already-up `up` printed none.
/// The in-process `up` prints with `println!`, which libtest captures, so
/// this runs [`re_sign_disclosure_child`] as a child of this test binary
/// with `--nocapture` and counts the lines on its stdout between markers.
#[test]
fn the_re_sign_disclosure_prints_once_per_successful_up() {
    if !cfg!(target_os = "macos") {
        eprintln!("skipping: macos_signature is macOS-only");
        return;
    }
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Seatbelt support");
        return;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "re_sign_disclosure_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("DEVCROFT_TEST_DISCLOSURE_CHILD", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut counts = Vec::new();
    let mut n = 0;
    for line in stdout.lines() {
        if line.contains("runs re-signed ad-hoc") {
            n += 1;
        }
        if line.contains("PHASE-END") {
            counts.push(n);
            n = 0;
        }
    }
    assert_eq!(
        counts,
        [1, 1, 0],
        "first up, already-up up, failed up:\n{stdout}"
    );
}

/// The child half of [`the_re_sign_disclosure_prints_once_per_successful_up`];
/// does nothing unless that test runs it.
#[test]
fn re_sign_disclosure_child() {
    if std::env::var_os("DEVCROFT_TEST_DISCLOSURE_CHILD").is_none() {
        return;
    }
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_scratch, _home, xdg_config, project, _env_guard, cleanup) =
        setup_env_and_project("disclose").expect("the parent checked the backend");
    let host = HostPlatform::current().unwrap();
    let tls = tls_fixture();
    let tar = write_tar_gz_bin_agent(&hardened_vendor_macho(&host));
    let sha = sha256_hex(&tar);
    let port = spawn_https_server(&tls, move |_| ServerBehavior::Bytes(tar.clone()));

    let manifest_toml = format!(
        "[sandbox]\nname = \"{}\"\n\n[network]\ndefault = \"deny\"\nallow = []\n",
        cleanup.name
    );
    std::fs::write(project.join("devcroft.toml"), &manifest_toml).unwrap();
    {
        let loaded = devcroft::config::load_verified_at(&project).unwrap();
        devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    }
    let (manifest, _) = parse(&manifest_toml).unwrap();
    let recipes_dir = xdg_config.join("devcroft/agents");
    std::fs::create_dir_all(&recipes_dir).unwrap();
    let recipe = make_recipe_toml(
        "fixture-agent",
        "1.0.0",
        &host.platform_id,
        &format!("https://127.0.0.1:{port}/agent.tar.gz"),
        &sha,
        host.arch,
        host.linux_libc,
        "13.0",
    )
    .replace(
        "min_os = \"13.0\"\n",
        "min_os = \"13.0\"\nmacos_signature = \"adhoc\"\n",
    );
    assert!(recipe.contains("macos_signature"));
    std::fs::write(recipes_dir.join("fixture-agent.toml"), recipe).unwrap();
    std::fs::write(
        xdg_config.join("devcroft/config.toml"),
        "[agent]\nname = \"fixture-agent\"\nauth = \"api-key\"\n\n\
         [agent.credentials.fixture-agent]\ncommand = [\"/bin/sh\", \"-c\", \"printf sk-fixture\"]\n",
    )
    .unwrap();

    let user_cfg: UserConfig = load_user_config().unwrap();
    let catalog = Catalog::load().unwrap();
    let flags = AgentCliFlags::default();
    let cred_opts = CredentialCmdOptions {
        stdin_is_tty: false,
        ..CredentialCmdOptions::from_host()
    };
    let agent_opts = UpAgentOptions {
        flags: &flags,
        user_config: &user_cfg,
        catalog: &catalog,
        cwd: &project,
        manifest_sandbox_name: &cleanup.name,
        materialize_opts: MaterializeOptions {
            fetch_limits: FetchLimits::default(),
            extract_limits: ExtractLimits::default(),
            custom_roots: Some(tls.roots.clone()),
            host: Some(host),
        },
        store: None,
        credential_opts: Some(&cred_opts),
    };
    let provider = CountingProvider::new();
    let up = |credentials: &[String]| {
        up_with_provider(
            &manifest,
            &project,
            &UpOptions {
                recreate: false,
                skip_hooks: true,
                tools: None,
                credentials,
                brokers: &[],
                agent: Some(&agent_opts),
            },
            &provider,
        )
    };

    assert_eq!(up(&[]).unwrap(), UpOutcome::Started);
    println!("PHASE-END first");
    assert_eq!(up(&[]).unwrap(), UpOutcome::AlreadyUp);
    println!("PHASE-END already-up");
    down(&cleanup.name).unwrap();
    // A requested credential the host doesn't have fails `up` before the
    // keeper starts.
    let missing = ["DEVCROFT_TEST_UNSET_CREDENTIAL".to_owned()];
    let err = up(&missing).unwrap_err();
    assert!(
        err.to_string().contains("DEVCROFT_TEST_UNSET_CREDENTIAL"),
        "{err}"
    );
    println!("PHASE-END failed");
}

/// A project whose `PATH` and one grant the test chooses.
struct PathProvider {
    path: Mutex<String>,
    grant: String,
}

impl ProviderEntry for PathProvider {
    fn resolve(&self, _: &Path) -> Result<Resolution, ProviderError> {
        Ok(Resolution {
            env: BTreeMap::from([
                ("PATH".to_owned(), self.path.lock().unwrap().clone()),
                // What a project might export: the agent's launch replaces it.
                ("FIXTURE_AGENT_SHELL".to_owned(), "/usr/bin/zsh".to_owned()),
            ]),
            unset: Vec::new(),
            read_only_grants: vec![self.grant.clone()],
            activation_script: None,
            services: ServiceSupport::Unsupported,
            ran_activation_hook: false,
        })
    }

    fn fingerprint(&self, _: &Path) -> Result<String, ProviderError> {
        Ok("agent-bash-fixture-fp".to_owned())
    }

    fn static_name(&self) -> &'static str {
        "nix"
    }

    fn tier(&self) -> Tier {
        Tier::Closure
    }
}

/// `add-agent-bash-shell` 3.2 and 3.3. The work is in
/// [`agent_without_bash_child`]; this parent reads the stderr that libtest
/// would capture, for the line that says the sandbox is down.
#[test]
fn an_agent_that_needs_bash_is_refused_without_one() {
    if !cfg!(target_os = "macos") {
        eprintln!("skipping: shell_env is macOS-only");
        return;
    }
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Seatbelt support");
        return;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "agent_without_bash_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("DEVCROFT_TEST_AGENT_BASH_CHILD", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{}\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(
        stderr.matches("is now down: the recreation failed").count(),
        1,
        "only the failed recreation says it:\n{stderr}"
    );
}

/// The child half of [`an_agent_that_needs_bash_is_refused_without_one`]; does
/// nothing unless that test runs it.
#[test]
fn agent_without_bash_child() {
    if std::env::var_os("DEVCROFT_TEST_AGENT_BASH_CHILD").is_none() {
        return;
    }
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (scratch, _home, xdg_config, project, _env_guard, cleanup) =
        setup_env_and_project("bash").expect("the parent checked the backend");
    let host = HostPlatform::current().unwrap();
    let tls = tls_fixture();
    let tar = write_tar_gz_bin_agent(&host_compatible_executable_bytes(&host));
    let sha = sha256_hex(&tar);
    let port = spawn_https_server(&tls, move |_| ServerBehavior::Bytes(tar.clone()));

    // The project's tools, with a `bash`, and without one.
    let tools = scratch.join("t");
    let with_bash = tools.join("with/bin");
    let without = tools.join("without/bin");
    std::fs::create_dir_all(&with_bash).unwrap();
    std::fs::create_dir_all(&without).unwrap();
    let bash = with_bash.join("bash");
    std::fs::write(&bash, "#!/bin/sh\nexec /bin/sh \"$@\"\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bash, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // The host's directories come last, as in a real provider's `PATH`; macOS
    // has a `/bin/bash`, which must not count.
    let path = |dir: &Path| format!("{}:/usr/bin:/bin", dir.display());
    assert!(Path::new("/bin/bash").exists());
    let provider = PathProvider {
        path: Mutex::new(path(&without)),
        grant: tools.to_string_lossy().into_owned(),
    };

    let manifest_toml = format!(
        "[sandbox]\nname = \"{}\"\n\n[network]\ndefault = \"deny\"\nallow = []\n",
        cleanup.name
    );
    std::fs::write(project.join("devcroft.toml"), &manifest_toml).unwrap();
    {
        let loaded = devcroft::config::load_verified_at(&project).unwrap();
        devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    }
    let (manifest, _) = parse(&manifest_toml).unwrap();
    let recipes_dir = xdg_config.join("devcroft/agents");
    std::fs::create_dir_all(&recipes_dir).unwrap();
    let recipe = make_recipe_toml(
        "fixture-agent",
        "1.0.0",
        &host.platform_id,
        &format!("https://127.0.0.1:{port}/agent.tar.gz"),
        &sha,
        host.arch,
        host.linux_libc,
        "13.0",
    )
    .replace(
        "[auth.api-key]\n",
        &format!(
            "[requires.{}]\nshell_env = [\"FIXTURE_AGENT_SHELL\"]\n\n[auth.api-key]\n",
            host.platform_id
        ),
    );
    assert!(recipe.contains("shell_env"));
    std::fs::write(recipes_dir.join("fixture-agent.toml"), recipe).unwrap();
    std::fs::write(
        xdg_config.join("devcroft/config.toml"),
        "[agent]\nname = \"fixture-agent\"\nauth = \"no-auth\"\n",
    )
    .unwrap();

    let user_cfg: UserConfig = load_user_config().unwrap();
    let catalog = Catalog::load().unwrap();
    let up = |recreate: bool, no_agent: bool| {
        let flags = AgentCliFlags {
            no_agent,
            ..AgentCliFlags::default()
        };
        up_with_provider(
            &manifest,
            &project,
            &UpOptions {
                recreate,
                skip_hooks: true,
                tools: None,
                credentials: &[],
                brokers: &[],
                agent: Some(&UpAgentOptions {
                    flags: &flags,
                    user_config: &user_cfg,
                    catalog: &catalog,
                    cwd: &project,
                    manifest_sandbox_name: &cleanup.name,
                    materialize_opts: MaterializeOptions {
                        fetch_limits: FetchLimits::default(),
                        extract_limits: ExtractLimits::default(),
                        custom_roots: Some(tls.roots.clone()),
                        host: Some(host.clone()),
                    },
                    store: None,
                    credential_opts: None,
                }),
            },
            &provider,
        )
    };
    let assert_refused = |err: UpError| {
        assert!(matches!(err, UpError::Provider(_)), "{err}");
        let msg = err.to_string();
        for part in ["`fixture-agent`", "`bash`", "`--no-agent`"] {
            assert!(msg.contains(part), "{part} missing: {msg}");
        }
    };
    let paths = StatePaths::new(&cleanup.name).unwrap();

    // A first `up` is refused and leaves nothing.
    assert_refused(up(false, false).unwrap_err());
    assert_eq!(health(&paths).unwrap(), Health::None);
    assert!(!paths.root.exists(), "a refused first up left state");

    // The control: the same project without the agent comes up.
    assert_eq!(up(false, true).unwrap(), UpOutcome::Started);
    assert_eq!(read_meta(&paths.meta).unwrap().unwrap().agent_shell, None);
    down(&cleanup.name).unwrap();
    rm(&cleanup.name).unwrap();

    // With a `bash` in the environment it comes up, records the path, shows
    // it, and gives it to the agent instead of what the project exports.
    *provider.path.lock().unwrap() = path(&with_bash);
    assert_eq!(up(false, false).unwrap(), UpOutcome::Started);
    let recorded = std::fs::read(&paths.meta).unwrap();
    let meta = read_meta(&paths.meta).unwrap().unwrap();
    let bash = bash.to_string_lossy().into_owned();
    assert_eq!(meta.agent_shell.as_deref(), Some(bash.as_str()));
    assert!(!meta.read_only_grants.iter().any(|g| g.starts_with("/bin")));
    let AgentMetaState::Selected(rec) = &meta.agent_state else {
        panic!("no agent recorded");
    };
    let (env, _) = devcroft::agent_package::build_agent_launch_env(
        rec,
        &meta.agent_stripped_runtime_env,
        meta.agent_shell.as_deref(),
    );
    assert_eq!(env.get("FIXTURE_AGENT_SHELL"), Some(&bash));
    let render = Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args(["policy", "--render"])
        .current_dir(&project)
        .output()
        .unwrap();
    let render = String::from_utf8_lossy(&render.stdout).into_owned();
    assert!(
        has_render_entry(
            &render,
            &format!("FIXTURE_AGENT_SHELL = {bash} (agent only)"),
            "agent:fixture-agent"
        ),
        "{render}"
    );

    // The project loses its `bash`: the recreation fails after the old keeper
    // stopped, and the previous record stays.
    *provider.path.lock().unwrap() = path(&without);
    assert_refused(up(true, false).unwrap_err());
    assert!(!matches!(health(&paths).unwrap(), Health::Healthy(_)));
    assert_eq!(std::fs::read(&paths.meta).unwrap(), recorded);
}
