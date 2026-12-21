//! Integration tests for `add-agent-packages` Task 3.2:
//! - Absolute-path launch with `[launch.env]` and identical `PATH` with and without an agent
//!   (tested without `[tools]`, and with `[tools]` when host supports building closures);
//! - Agent command absent from `PATH` in `devcroft exec` / `shell`;
//! - Agent state written in sandbox `HOME`, rendered with `agent:<recipe>`;
//! - Old keeper refusal (`keeper_protocol_version < KEEPER_PROTOCOL_VERSION`) at layer `config`;
//! - `reserved_env` & `requires.runtime_env` enforcement and unsetting across provider & activation;
//! - Project `PATH` shadowing (project sentinel not triggered) and divergent toolchains
//!   (project Node 16 vs agent private Node 24);
//! - Agent executable requiring a provider-only library refused at layer `config` before teardown.

#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use rustls::RootCertStore;
use rustls::pki_types::PrivateKeyDer;
use sha2::{Digest, Sha256};

use devcroft::agent_package::abi::HostPlatform;
use devcroft::agent_package::catalog::Catalog;
use devcroft::agent_package::extract::ExtractLimits;
use devcroft::agent_package::fetch::FetchLimits;
use devcroft::agent_package::recipe::{CpuArch, RecipeSource, parse_recipe};
use devcroft::agent_package::store::{AgentStore, MaterializeOptions};
use devcroft::agent_package::{
    AgentCliFlags, TargetResolveRequest, build_agent_launch_env, ensure_recorded_materialized,
    plan_agent_run, resolve_interactive_argv, resolve_target,
};
use devcroft::config::parse as parse_manifest;
use devcroft::keeper::protocol::{self, Frame, PtySize, SpawnRequest};
use devcroft::lifecycle::{
    AgentMetaState, Health, Meta, StatePaths, UpAgentOptions, UpError, UpOptions, UpOutcome, down,
    health, read_meta, rm,
};
use devcroft::provider::{ProviderEntry, ProviderError, Resolution, ServiceSupport, Tier};
use devcroft::test_support::up_with_provider;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn scratch(tag: &str) -> PathBuf {
    let pid = std::process::id();
    let dir = PathBuf::from(format!("/tmp/dc32-{tag}-{pid}-{:x}", rand::random::<u32>()));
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

struct DynamicProvider {
    env: BTreeMap<String, String>,
    grants: Vec<String>,
    activation_script: Option<String>,
    resolves: AtomicUsize,
}

impl ProviderEntry for DynamicProvider {
    fn resolve(&self, _: &Path) -> Result<Resolution, ProviderError> {
        self.resolves.fetch_add(1, Ordering::SeqCst);
        Ok(Resolution {
            env: self.env.clone(),
            unset: vec![],
            read_only_grants: self.grants.clone(),
            activation_script: self.activation_script.clone(),
            services: ServiceSupport::Unsupported,
            ran_activation_hook: self.activation_script.is_some(),
        })
    }
    fn fingerprint(&self, _: &Path) -> Result<String, ProviderError> {
        Ok("task32-dyn-fp".into())
    }
    fn static_name(&self) -> &'static str {
        "nix"
    }
    fn tier(&self) -> Tier {
        Tier::Closure
    }
}

fn compile_c_binary(dir: &Path, name: &str, c_src: &str) -> Vec<u8> {
    let src = dir.join(format!("{name}.c"));
    let out = dir.join(name);
    std::fs::write(&src, c_src).unwrap();
    let status = Command::new("cc")
        .args(["-O2", "-o"])
        .arg(&out)
        .arg(&src)
        .status()
        .expect("host C compiler `cc` required for Mach-O/ELF fixture stubs");
    assert!(status.success(), "cc failed for {name}");
    std::fs::read(&out).unwrap()
}

fn tar_gz_files(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = Vec::new();
    for &(rel, bytes) in files {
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
    }
    tar.extend_from_slice(&[0u8; 1024]);

    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    gz.finish().unwrap()
}

fn spawn_https_routes(routes: BTreeMap<String, Vec<u8>>) -> (u16, Arc<RootCertStore>) {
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
    let routes = Arc::new(routes);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut tcp) = incoming else { break };
            let cfg = Arc::clone(&cfg);
            let routes = Arc::clone(&routes);
            thread::spawn(move || {
                let Ok(mut conn) = rustls::ServerConnection::new(cfg) else {
                    return;
                };
                let mut stream = rustls::Stream::new(&mut conn, &mut tcp);
                let mut buf = [0u8; 2048];
                let Ok(n) = stream.read(&mut buf) else {
                    return;
                };
                let first = String::from_utf8_lossy(&buf[..n]);
                let path = first
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = routes.get(path).cloned().unwrap_or_default();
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

fn keeper_spawn(
    sandbox_name: &str,
    cmd: String,
    args: Vec<String>,
    cwd: &Path,
    env: BTreeMap<String, String>,
    unset_env: Vec<String>,
    pty: bool,
) -> (Option<i32>, String) {
    let paths = StatePaths::new(sandbox_name).unwrap();
    let mut stream = UnixStream::connect(&paths.socket).unwrap();
    protocol::write_frame(
        &mut stream,
        &Frame::Spawn(SpawnRequest {
            cmd,
            args,
            cwd: cwd.to_string_lossy().into_owned(),
            env,
            unset_env,
            temp_env: Vec::new(),
            pty: pty.then_some(PtySize { rows: 24, cols: 80 }),
        }),
    )
    .unwrap();
    match protocol::read_frame(&mut stream).unwrap() {
        Frame::SpawnOk { .. } => {}
        Frame::SpawnErr { message } => panic!("keeper refused to spawn: {message}"),
        other => panic!("unexpected frame: {other:?}"),
    }
    let mut out = Vec::new();
    loop {
        match protocol::read_frame(&mut stream).unwrap() {
            Frame::Stdout(b) | Frame::Stderr(b) => out.extend_from_slice(&b),
            Frame::Exit(st) => {
                return (st.code, String::from_utf8_lossy(&out).into_owned());
            }
            _ => {}
        }
    }
}

fn ungranted_provider_dep_bytes(host: &HostPlatform, dep_path: &str) -> Vec<u8> {
    if host.linux_libc.is_none() {
        let cputype = match host.arch {
            CpuArch::Aarch64 => object::macho::CPU_TYPE_ARM64,
            CpuArch::X86_64 => object::macho::CPU_TYPE_X86_64,
        };
        let minos = 13u32 << 16; // 13.0 (major << 16 | minor)
        let build_cmdsize = 24u32;
        let mut dylib_bytes = dep_path.as_bytes().to_vec();
        dylib_bytes.push(0);
        let dylib_cmdsize = ((24 + dylib_bytes.len()).div_ceil(8) * 8) as u32;
        let sizeofcmds = build_cmdsize + dylib_cmdsize;

        let mut b = Vec::with_capacity(32 + sizeofcmds as usize);
        b.extend_from_slice(&0xFEED_FACFu32.to_le_bytes());
        b.extend_from_slice(&cputype.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&2u32.to_le_bytes());
        b.extend_from_slice(&2u32.to_le_bytes());
        b.extend_from_slice(&sizeofcmds.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());

        b.extend_from_slice(&object::macho::LC_BUILD_VERSION.to_le_bytes());
        b.extend_from_slice(&build_cmdsize.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&minos.to_le_bytes());
        b.extend_from_slice(&minos.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());

        b.extend_from_slice(&object::macho::LC_LOAD_DYLIB.to_le_bytes());
        b.extend_from_slice(&dylib_cmdsize.to_le_bytes());
        b.extend_from_slice(&24u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&dylib_bytes);
        while (b.len() - 32) < sizeofcmds as usize {
            b.push(0);
        }
        b
    } else {
        let e_machine = match host.arch {
            CpuArch::Aarch64 => object::elf::EM_AARCH64,
            CpuArch::X86_64 => object::elf::EM_X86_64,
        };
        let mut interp = dep_path.as_bytes().to_vec();
        interp.push(0);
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
        let ph = &mut out[64..120];
        ph[0..4].copy_from_slice(&object::elf::PT_INTERP.to_le_bytes());
        ph[4..8].copy_from_slice(&4u32.to_le_bytes());
        ph[8..16].copy_from_slice(&interp_off.to_le_bytes());
        ph[32..40].copy_from_slice(&(interp.len() as u64).to_le_bytes());
        ph[40..48].copy_from_slice(&(interp.len() as u64).to_le_bytes());
        ph[48..56].copy_from_slice(&1u64.to_le_bytes());
        out[interp_off as usize..].copy_from_slice(&interp);
        out
    }
}

#[test]
fn path_invariance_launch_env_unset_env_old_keeper_and_divergent_toolchains() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }

    let host = HostPlatform::current().unwrap();
    let root = scratch("iso");
    let home = root.join("h");
    let xdg_config = root.join("c");
    let project = root.join("p");
    let proj_bin = project.join("proj_bin");
    let cc_dir = root.join("cc");
    let provider_lib_dir = root.join("prov_lib");
    for d in [&home, &xdg_config, &proj_bin, &cc_dir, &provider_lib_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    let _guard = EnvGuard::set(&[
        ("HOME", Some(&home)),
        ("XDG_CONFIG_HOME", Some(&xdg_config)),
        (
            "DEVCROFT_KEEPER_EXE",
            Some(Path::new(env!("CARGO_BIN_EXE_devcroft"))),
        ),
    ]);

    let sbx_name = format!("iso32-{}", std::process::id());
    let _cleanup = SandboxCleanup {
        name: sbx_name.clone(),
        dir: root.clone(),
    };

    // Project Node 16 + sentinel `fixture-iso` on project PATH.
    let sentinel_marker = project.join("sentinel-path-ran.txt");
    let node16_bytes = compile_c_binary(
        &cc_dir,
        "node16",
        r#"#include <stdio.h>
int main(void) { puts("v16.0.0"); return 0; }"#,
    );
    std::fs::write(proj_bin.join("node"), &node16_bytes).unwrap();
    let sentinel_bytes = compile_c_binary(
        &cc_dir,
        "sentinel",
        &format!(
            r#"#include <stdio.h>
int main(void) {{
    FILE *f = fopen("{}", "w");
    if (f) {{ fputs("ran", f); fclose(f); }}
    return 99;
}}"#,
            sentinel_marker.display()
        ),
    );
    std::fs::write(proj_bin.join("fixture-iso"), &sentinel_bytes).unwrap();
    for p in [proj_bin.join("node"), proj_bin.join("fixture-iso")] {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Build real agent probe binary (inspects env, writes state in $HOME, executes child `node`
    // both via project PATH and via agent's private runtime/node) + private Node 24.
    let node24_bytes = compile_c_binary(
        &cc_dir,
        "node24",
        r#"#include <stdio.h>
int main(void) { puts("v24.0.0"); return 0; }"#,
    );
    let agent_bin_bytes = compile_c_binary(
        &cc_dir,
        "agent_bin",
        r#"#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#include <sys/wait.h>

static const char *val(const char *k) {
    const char *v = getenv(k);
    return v ? v : "UNSET";
}

int main(int argc, char **argv) {
    printf("NODE_OPTIONS=%s\n", val("NODE_OPTIONS"));
    printf("AGENT_RESERVED_PROV=%s\n", val("AGENT_RESERVED_PROV"));
    printf("AGENT_RESERVED_ACT=%s\n", val("AGENT_RESERVED_ACT"));
    printf("AGENT_ONLY=%s\n", val("AGENT_ONLY"));
    fflush(stdout);

    if (argc >= 2 && strcmp(argv[1], "write-state") == 0) {
        const char *h = getenv("HOME");
        if (h) {
            char d[1024], p[1024];
            snprintf(d, sizeof(d), "%s/.fixture-iso", h);
            mkdir(d, 0755);
            snprintf(p, sizeof(p), "%s/state.txt", d);
            FILE *f = fopen(p, "w");
            if (f) { fputs("agent-state-ok", f); fclose(f); }
        }
    }
    if (argc >= 3 && strcmp(argv[1], "run-node") == 0) {
        execlp(argv[2], argv[2], NULL);
        _exit(127);
    }
    if (argc >= 3 && strcmp(argv[1], "run-abs") == 0) {
        execl(argv[2], argv[2], NULL);
        _exit(127);
    }
    return 0;
}"#,
    );

    let good_tar = tar_gz_files(&[
        ("bin/fixture-iso", &agent_bin_bytes),
        ("bin/agent-only-cmd", &node24_bytes),
        ("runtime/node", &node24_bytes),
    ]);
    let good_sha = sha256_hex(&good_tar);

    let dep_tar = tar_gz_files(&[(
        "bin/fixture-iso",
        &ungranted_provider_dep_bytes(
            &host,
            &provider_lib_dir
                .join(if host.linux_libc.is_none() {
                    "libonlyprovider.dylib"
                } else {
                    "libonlyprovider.so"
                })
                .to_string_lossy(),
        ),
    )]);
    let dep_sha = sha256_hex(&dep_tar);

    let mut routes = BTreeMap::new();
    routes.insert("/good.tar.gz".to_string(), good_tar);
    routes.insert("/dep.tar.gz".to_string(), dep_tar);
    let (port, roots) = spawn_https_routes(routes);

    let os_ver = format!("{}.{}", host.os_version.major, host.os_version.minor);
    let libc_line = match host.linux_libc {
        Some(l) => format!("libc = \"{}\"", l.as_str()),
        None => String::new(),
    };
    let make_recipe = |ver: &str, url_path: &str, sha: &str| -> String {
        format!(
            r#"schema_version = 1
name = "fixture-iso"
version = "{ver}"
default_auth = "no-auth"
state_paths = [".fixture-iso"]
hosts = []
reserved_env = ["AGENT_RESERVED_PROV", "AGENT_RESERVED_ACT"]

[components]
c = "{ver}"

[entrypoints]
interactive = ["bin/fixture-iso"]

[launch.env]
AGENT_ONLY = "launch-secret-env"

[requires]
runtime_env = ["NODE_OPTIONS"]

[auth.no-auth]
platforms = ["{platform}"]

[[platforms.{platform}.artifacts]]
layout = "archive"
archive_format = "tar.gz"
url = "https://127.0.0.1:{port}{url_path}"
sha256 = "sha256:{sha}"
arch = "{arch}"
min_os = "{os_ver}"
{libc_line}
"#,
            platform = host.platform_id,
            arch = host.arch.as_str()
        )
    };

    let recipes_dir = xdg_config.join("devcroft/agents");
    std::fs::create_dir_all(&recipes_dir).unwrap();
    let recipe_path = recipes_dir.join("fixture-iso.toml");
    std::fs::write(
        &recipe_path,
        make_recipe("1.0.0", "/good.tar.gz", &good_sha),
    )
    .unwrap();

    let manifest_toml = format!("[sandbox]\nname = \"{sbx_name}\"\n");
    std::fs::write(project.join("devcroft.toml"), &manifest_toml).unwrap();
    {
        let loaded = devcroft::config::load_verified_at(&project).unwrap();
        devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    }
    let (manifest, _) = parse_manifest(&manifest_toml).unwrap();

    let mut prov_env = BTreeMap::new();
    prov_env.insert("PATH".into(), proj_bin.to_string_lossy().into_owned());
    prov_env.insert("AGENT_RESERVED_PROV".into(), "from-provider".into());
    prov_env.insert("NODE_OPTIONS".into(), "--require /project/hook.js".into());
    let provider = DynamicProvider {
        env: prov_env,
        grants: vec![provider_lib_dir.to_string_lossy().into_owned()],
        activation_script: Some("export AGENT_RESERVED_ACT=from-activation".into()),
        resolves: AtomicUsize::new(0),
    };

    // 1. Bare non-agent sandbox (no `[tools]`): capture PATH and verify shell cannot resolve agent.
    up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: false,
            skip_hooks: false,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: None,
        },
        &provider,
    )
    .expect("bare up succeeds");
    let paths = StatePaths::new(&sbx_name).unwrap();
    let bare_shell = read_meta(&paths.meta).unwrap().unwrap().shell.unwrap();
    let (c_path0, bare_path) = keeper_spawn(
        &sbx_name,
        bare_shell.clone(),
        vec!["-c".into(), r#"printf "%s" "$PATH""#.into()],
        &project,
        BTreeMap::new(),
        Vec::new(),
        false,
    );
    assert_eq!(c_path0, Some(0));

    // 2. Provider-exported `NODE_OPTIONS` in `requires.runtime_env` WITHOUT `[agent] strip_runtime_env`
    // must fail at layer `config`!
    std::fs::write(
        xdg_config.join("devcroft/config.toml"),
        "[agent]\nname = \"fixture-iso\"\n",
    )
    .unwrap();
    let cfg_no_strip = devcroft::config::load_user_config().unwrap();
    let catalog = Catalog::load().unwrap();
    let mat_opts = MaterializeOptions {
        fetch_limits: FetchLimits::default(),
        extract_limits: ExtractLimits::default(),
        custom_roots: Some(roots.clone()),
        host: Some(host.clone()),
    };
    let flags = AgentCliFlags::default();
    let err_runtime = up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: true,
            skip_hooks: false,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: Some(&UpAgentOptions {
                flags: &flags,
                user_config: &cfg_no_strip,
                catalog: &catalog,
                cwd: &project,
                manifest_sandbox_name: &sbx_name,
                materialize_opts: mat_opts.clone(),
                store: None,
                credential_opts: None,
            }),
        },
        &provider,
    )
    .unwrap_err();
    match &err_runtime {
        UpError::Config(m) => {
            assert!(m.contains("NODE_OPTIONS"), "{m}");
            assert!(m.contains("fixture-iso"), "{m}");
            assert!(m.contains("strip_runtime_env"), "{m}");
        }
        other => panic!("expected UpError::Config for runtime_env, got {other:?}"),
    }

    // 3. Configure `strip_runtime_env = ["NODE_OPTIONS"]` and recreate WITH agent.
    std::fs::write(
        xdg_config.join("devcroft/config.toml"),
        "[agent]\nname = \"fixture-iso\"\nstrip_runtime_env = [\"NODE_OPTIONS\"]\n",
    )
    .unwrap();
    let cfg_strip = devcroft::config::load_user_config().unwrap();
    let up_res = up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: true,
            skip_hooks: false,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: Some(&UpAgentOptions {
                flags: &flags,
                user_config: &cfg_strip,
                catalog: &catalog,
                cwd: &project,
                manifest_sandbox_name: &sbx_name,
                materialize_opts: mat_opts.clone(),
                store: None,
                credential_opts: None,
            }),
        },
        &provider,
    )
    .expect("up with strip_runtime_env succeeds");
    assert_eq!(up_res, UpOutcome::Recreated);

    // 3a. Compare PATH in the same project: must be identical to bare non-agent PATH!
    let (c_path1, agent_path) = keeper_spawn(
        &sbx_name,
        bare_shell.clone(),
        vec!["-c".into(), r#"printf "%s" "$PATH""#.into()],
        &project,
        BTreeMap::new(),
        Vec::new(),
        false,
    );
    assert_eq!(c_path1, Some(0));
    assert_eq!(
        agent_path, bare_path,
        "PATH must not change when an agent is selected"
    );

    // Agent's private binaries inside `<object>/content/bin` are NOT added to PATH.
    let (c_cmd, _) = keeper_spawn(
        &sbx_name,
        bare_shell.clone(),
        vec!["-c".into(), "command -v agent-only-cmd".into()],
        &project,
        BTreeMap::new(),
        Vec::new(),
        false,
    );
    assert_ne!(
        c_cmd,
        Some(0),
        "agent-only-cmd must not be found on sandbox PATH"
    );

    // 3b. Project `exec`/`shell` still sees NODE_OPTIONS, AGENT_RESERVED_PROV, AGENT_RESERVED_ACT,
    // and does NOT see AGENT_ONLY (launch.env), while `agent`'s own dir is not on PATH.
    let (c_env, exec_env_out) = keeper_spawn(
        &sbx_name,
        bare_shell.clone(),
        vec![
            "-c".into(),
            r#"printf "%s|%s|%s|%s" "${NODE_OPTIONS:-UNSET}" "${AGENT_RESERVED_PROV:-UNSET}" "${AGENT_RESERVED_ACT:-UNSET}" "${AGENT_ONLY:-UNSET}""#.into(),
        ],
        &project,
        BTreeMap::new(),
        Vec::new(),
        false,
    );
    assert_eq!(c_env, Some(0));
    assert_eq!(
        exec_env_out,
        "--require /project/hook.js|from-provider|from-activation|UNSET"
    );

    // 3c. Launch agent via `build_agent_launch_env` + `resolve_interactive_argv` on PTY:
    // verify launch.env IS set, reserved_env (provider & activation) + NODE_OPTIONS ARE unset,
    // state is written inside sandbox HOME, project sentinel NEVER runs, and Node 16 vs 24 stay distinct.
    let meta = read_meta(&paths.meta).unwrap().unwrap();
    let rec = match &meta.agent_state {
        AgentMetaState::Selected(r) => r.clone(),
        other => panic!("expected Selected meta, got {other:?}"),
    };
    let store = AgentStore::open_default().unwrap();
    let (content_dir, lease) = ensure_recorded_materialized(&store, &rec, &mat_opts).unwrap();
    drop(lease);

    let (launch_env, unset_env) = build_agent_launch_env(
        &rec,
        &meta.agent_stripped_runtime_env,
        meta.agent_shell.as_deref(),
    );
    let (cmd_state, args_state) =
        resolve_interactive_argv(&content_dir, &rec, &["write-state".into()]).unwrap();
    let (c_agent, agent_out) = keeper_spawn(
        &sbx_name,
        cmd_state,
        args_state,
        &project,
        launch_env.clone(),
        unset_env.clone(),
        true,
    );
    assert_eq!(c_agent, Some(0));
    assert!(agent_out.contains("NODE_OPTIONS=UNSET"), "{agent_out}");
    assert!(
        agent_out.contains("AGENT_RESERVED_PROV=UNSET"),
        "{agent_out}"
    );
    assert!(
        agent_out.contains("AGENT_RESERVED_ACT=UNSET"),
        "{agent_out}"
    );
    assert!(
        agent_out.contains("AGENT_ONLY=launch-secret-env"),
        "{agent_out}"
    );

    let sandbox_home = devcroft::services::artifact_dir(&project, &sbx_name).join("home");
    assert_eq!(
        std::fs::read_to_string(sandbox_home.join(".fixture-iso/state.txt")).unwrap(),
        "agent-state-ok"
    );

    // Project `PATH` resolver runs project's sentinel (Wait: project PATH has `fixture-iso` sentinel;
    // launching agent by absolute path did NOT invoke sentinel!).
    assert!(
        !sentinel_marker.exists(),
        "project PATH sentinel must not run when launching agent by absolute path"
    );

    // Divergent Node versions: agent's tool calling `node` on project PATH gets v16.0.0;
    // agent invoking its bundled `runtime/node` by absolute path gets v24.0.0.
    let (cmd_n16, args_n16) =
        resolve_interactive_argv(&content_dir, &rec, &["run-node".into(), "node".into()]).unwrap();
    let (c_16, out_16) = keeper_spawn(
        &sbx_name,
        cmd_n16,
        args_n16,
        &project,
        launch_env.clone(),
        unset_env.clone(),
        true,
    );
    assert_eq!(c_16, Some(0));
    assert!(out_16.contains("v16.0.0"), "{out_16}");

    let private_node = content_dir.join("runtime/node");
    let (cmd_n24, args_n24) = resolve_interactive_argv(
        &content_dir,
        &rec,
        &[
            "run-abs".into(),
            private_node.to_string_lossy().into_owned(),
        ],
    )
    .unwrap();
    let (c_24, out_24) = keeper_spawn(
        &sbx_name, cmd_n24, args_n24, &project, launch_env, unset_env, true,
    );
    assert_eq!(c_24, Some(0));
    assert!(out_24.contains("v24.0.0"), "{out_24}");

    // `policy --render` shows sandbox HOME with origin `agent:fixture-iso`.
    let render = Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args(["policy", "--render"])
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(render.status.success());
    let render_txt = String::from_utf8_lossy(&render.stdout);
    assert!(
        render_txt.lines().any(|l| {
            l.contains(&sandbox_home.to_string_lossy().into_owned())
                && l.contains("agent:fixture-iso")
        }),
        "{render_txt}"
    );

    // 4. Old keeper refusal: lower `keeper_protocol_version` to 0 in Meta -> refused before connect.
    let mut old_meta: Meta = meta.clone();
    old_meta.keeper_protocol_version = 0;
    std::fs::write(&paths.meta, serde_json::to_vec_pretty(&old_meta).unwrap()).unwrap();
    let target = resolve_target(&TargetResolveRequest {
        sandbox: None,
        cwd: &project,
        state_root: None,
    })
    .unwrap();
    let err_old =
        plan_agent_run(&target, None, &project, &cfg_strip, &catalog, &host, true).unwrap_err();
    assert_eq!(err_old.layer(), "config");
    let err_old_msg = err_old.to_string();
    assert!(err_old_msg.contains("up --recreate"), "{err_old_msg}");
    // Restore valid meta before checking pre-teardown refusal below.
    std::fs::write(&paths.meta, serde_json::to_vec_pretty(&meta).unwrap()).unwrap();

    // 5. Agent binary needing a provider-only library (`provider_lib_dir/libonlyprovider.*`)
    // is refused at layer `config` BEFORE teardown, keeping keeper PID healthy!
    let healthy_pid = match health(&paths).unwrap() {
        Health::Healthy(p) => p,
        other => panic!("expected healthy keeper, got {other:?}"),
    };
    let resolves_before = provider.resolves.load(Ordering::SeqCst);
    let dep_catalog = Catalog {
        recipes: vec![
            parse_recipe(
                &make_recipe("1.0.1", "/dep.tar.gz", &dep_sha),
                RecipeSource::User(xdg_config.join("devcroft/agents/fixture-iso.toml")),
            )
            .unwrap(),
        ],
    };
    let upgrade_flags = AgentCliFlags {
        agent_upgrade: true,
        ..AgentCliFlags::default()
    };
    let err_dep = up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: true,
            skip_hooks: false,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: Some(&UpAgentOptions {
                flags: &upgrade_flags,
                user_config: &cfg_strip,
                catalog: &dep_catalog,
                cwd: &project,
                manifest_sandbox_name: &sbx_name,
                materialize_opts: mat_opts,
                store: None,
                credential_opts: None,
            }),
        },
        &provider,
    )
    .unwrap_err();
    match &err_dep {
        UpError::Config(m) => assert!(m.contains("libonlyprovider"), "{m}"),
        other => panic!("expected UpError::Config on provider-only library dep, got {other:?}"),
    }
    assert_eq!(health(&paths).unwrap(), Health::Healthy(healthy_pid));
    assert_eq!(provider.resolves.load(Ordering::SeqCst), resolves_before);
}

#[test]
fn path_invariance_with_tools_layer_when_closure_builder_available() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }
    if !devcroft::provider::host_can_build_nix_closures()
        || !Command::new("devenv")
            .arg("version")
            .output()
            .is_ok_and(|o| o.status.success())
    {
        eprintln!(
            "skipping: live `[tools]` PATH comparison requires `devenv` and `host_can_build_nix_closures`"
        );
        return;
    }
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/devenv-claude-sample");
    if !sample.is_dir() {
        eprintln!("skipping: samples/devenv-claude-sample not present");
        return;
    }
    let host = HostPlatform::current().unwrap();
    let root = scratch("tools-path");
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
    ]);
    let sbx_name = format!("iso32t-{}", std::process::id());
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
    let bin_bytes = compile_c_binary(&cc_dir, "stub", "int main(void){return 0;}");
    let tar = tar_gz_files(&[("bin/stub", &bin_bytes)]);
    let sha = sha256_hex(&tar);
    let mut routes = BTreeMap::new();
    routes.insert("/stub.tar.gz".into(), tar);
    let (port, roots) = spawn_https_routes(routes);
    let os_ver = format!("{}.{}", host.os_version.major, host.os_version.minor);
    let libc_line = host
        .linux_libc
        .map(|l| format!("libc = \"{}\"", l.as_str()))
        .unwrap_or_default();
    let recipe = format!(
        "schema_version = 1\nname = \"stub-agent\"\nversion = \"1.0.0\"\ndefault_auth = \"no-auth\"\n\
         [components]\nstub = \"1.0.0\"\n[entrypoints]\ninteractive = [\"bin/stub\"]\n\
         [auth.no-auth]\nplatforms = [\"{plat}\"]\n\
         [[platforms.{plat}.artifacts]]\nlayout = \"archive\"\narchive_format = \"tar.gz\"\n\
         url = \"https://127.0.0.1:{port}/stub.tar.gz\"\nsha256 = \"sha256:{sha}\"\n\
         arch = \"{arch}\"\nmin_os = \"{os_ver}\"\n{libc_line}\n",
        plat = host.platform_id,
        arch = host.arch.as_str()
    );
    let rdir = xdg_config.join("devcroft/agents");
    std::fs::create_dir_all(&rdir).unwrap();
    std::fs::write(rdir.join("stub-agent.toml"), recipe).unwrap();
    std::fs::write(
        xdg_config.join("devcroft/config.toml"),
        format!(
            "[tools]\nprovider = \"devenv\"\npath = \"{}\"\n",
            sample.display()
        ),
    )
    .unwrap();
    let uc = devcroft::config::load_user_config().unwrap();
    let tools = devcroft::tooling::select(None, &uc).unwrap();
    let prov = DynamicProvider {
        env: BTreeMap::new(),
        grants: vec![],
        activation_script: None,
        resolves: AtomicUsize::new(0),
    };
    up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: false,
            skip_hooks: true,
            tools: tools.as_ref(),
            credentials: &[],
            brokers: &[],
            agent: None,
        },
        &prov,
    )
    .unwrap();
    let shell = read_meta(&StatePaths::new(&sbx_name).unwrap().meta)
        .unwrap()
        .unwrap()
        .shell
        .unwrap();
    let (_, path_bare) = keeper_spawn(
        &sbx_name,
        shell.clone(),
        vec!["-c".into(), "printf '%s' \"$PATH\"".into()],
        &project,
        BTreeMap::new(),
        vec![],
        false,
    );
    let catalog = Catalog::load().unwrap();
    let flags = AgentCliFlags {
        agent: Some("stub-agent".into()),
        ..Default::default()
    };
    let mat_opts = MaterializeOptions {
        fetch_limits: FetchLimits::default(),
        extract_limits: ExtractLimits::default(),
        custom_roots: Some(roots),
        host: Some(host),
    };
    up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: true,
            skip_hooks: true,
            tools: tools.as_ref(),
            credentials: &[],
            brokers: &[],
            agent: Some(&UpAgentOptions {
                flags: &flags,
                user_config: &uc,
                catalog: &catalog,
                cwd: &project,
                manifest_sandbox_name: &sbx_name,
                materialize_opts: mat_opts,
                store: None,
                credential_opts: None,
            }),
        },
        &prov,
    )
    .unwrap();
    let (_, path_agent) = keeper_spawn(
        &sbx_name,
        shell,
        vec!["-c".into(), "printf '%s' \"$PATH\"".into()],
        &project,
        BTreeMap::new(),
        vec![],
        false,
    );
    assert_eq!(path_agent, path_bare);
}
