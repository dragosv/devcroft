//! End-to-end fresh-project `devcroft agent run` + broker + `fake-llm` test
//! (`add-agent-packages` 3.5, deterministic Level 3/4 CI leg):
//! - Packages `model-loop-agent` as a user `single-binary` recipe downloaded
//!   over HTTPS, verified by SHA-256 and executable headers into a `0o555` object;
//! - Fresh project with empty `[network] allow = []` (`default = "deny"`) and a
//!   provider-supplied `project-check-tool` binary on `PATH`;
//! - Verifies identical sandbox `PATH` vs a no-agent control sandbox, placeholder
//!   credential inside the sandbox, `agent:<recipe>` origins in `policy --render`,
//! - Runs `devcroft agent run --sandbox <name>` attached to an `openpty` PTY so
//!   the agent edits `src/greeting.txt`, executes `run_test.sh` (which runs
//!   `project-check-tool`), produces `report.json`, emits zero OSC 7501 frames
//!   (`OSC-05`), and sends every model turn through the broker to `fake-llm`
//!   with `Bearer sk-synthetic-agent-35`.

#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::FromRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use devcroft::agent_package::extract::ExtractLimits;
use devcroft::agent_package::fetch::FetchLimits;
use devcroft::agent_package::store::{AgentStore, MaterializeOptions};
use devcroft::agent_package::{AgentCliFlags, Catalog, HostPlatform};
use devcroft::config::{load_user_config, parse as parse_manifest};
use devcroft::lifecycle::{UpAgentOptions, UpOptions, UpOutcome, down, rm};
use devcroft::provider::{ProviderEntry, ProviderError, Resolution, ServiceSupport, Tier};
use devcroft::test_support::up_with_provider;
use rustls::RootCertStore;
use rustls::pki_types::PrivateKeyDer;
use sha2::{Digest, Sha256};

static ENV_LOCK: Mutex<()> = Mutex::new(());
static FIXTURE_BINS: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();

fn build_fixture_binaries() -> &'static (PathBuf, PathBuf) {
    FIXTURE_BINS.get_or_init(|| {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("Cargo.toml");
        let status = Command::new("cargo")
            .args([
                "build",
                "--locked",
                "--manifest-path",
                manifest.to_str().unwrap(),
                "--bin",
                "model-loop-agent",
                "--bin",
                "fake-llm",
            ])
            .status()
            .unwrap();
        assert!(status.success(), "building fixture binaries failed");
        let target_debug = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("target")
            .join("debug");
        (
            target_debug.join("model-loop-agent"),
            target_debug.join("fake-llm"),
        )
    })
}

struct ProjectToolProvider {
    tool_dir: PathBuf,
}

impl ProviderEntry for ProjectToolProvider {
    fn resolve(&self, _: &Path) -> Result<Resolution, ProviderError> {
        let mut env = BTreeMap::new();
        env.insert(
            "PATH".to_owned(),
            self.tool_dir.to_string_lossy().into_owned(),
        );
        Ok(Resolution {
            env,
            unset: Vec::new(),
            read_only_grants: vec![self.tool_dir.to_string_lossy().into_owned()],
            activation_script: None,
            services: ServiceSupport::Unsupported,
            ran_activation_hook: false,
        })
    }

    fn fingerprint(&self, _: &Path) -> Result<String, ProviderError> {
        Ok("agent-e2e-fake-llm-fp".to_owned())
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
    fn set(vars: &[(&'static str, Option<&str>)]) -> Self {
        let mut saved = Vec::with_capacity(vars.len());
        for &(k, v) in vars {
            saved.push((k, std::env::var_os(k)));
            // SAFETY: serialized under `ENV_LOCK`.
            unsafe {
                match v {
                    Some(val) => std::env::set_var(k, val),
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
            // SAFETY: serialized under `ENV_LOCK`.
            unsafe {
                match old {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

fn chmod_recursive_writable(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return;
        }
        let mode = if meta.is_dir() { 0o755 } else { 0o644 };
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
        if meta.is_dir()
            && let Ok(entries) = fs::read_dir(path)
        {
            for entry in entries.flatten() {
                chmod_recursive_writable(&entry.path());
            }
        }
    }
}

struct ScratchCleanup {
    sandboxes: Vec<String>,
    dir: PathBuf,
}

impl Drop for ScratchCleanup {
    fn drop(&mut self) {
        for name in &self.sandboxes {
            let _ = down(name);
            let _ = rm(name);
        }
        chmod_recursive_writable(&self.dir);
        let _ = fs::remove_dir_all(&self.dir);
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

fn spawn_binary_https_server(tls: &TlsFixture, expected_path: &'static str, body: Vec<u8>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Arc::clone(&tls.config);
    let body = Arc::new(body);

    thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut tcp) = incoming else { break };
            let cfg = Arc::clone(&config);
            let data = Arc::clone(&body);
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
                if path == expected_path {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(&data);
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
                let _ = stream.flush();
            });
        }
    });

    port
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct PtyRunner {
    master: File,
    slave_fd: libc::c_int,
    buffered: Vec<u8>,
}

impl PtyRunner {
    fn open(rows: u16, cols: u16) -> Self {
        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `master_fd`/`slave_fd` point to valid stack integers and `ws` is initialized.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master_fd,
                    &mut slave_fd,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &ws as *const libc::winsize as *mut libc::winsize,
                )
            },
            0
        );
        // SAFETY: `master_fd` is a valid owned PTY master fd from `openpty`.
        let master = unsafe { File::from_raw_fd(master_fd) };
        Self {
            master,
            slave_fd,
            buffered: Vec::new(),
        }
    }

    fn dup_stdio(&self) -> Stdio {
        // SAFETY: `self.slave_fd` is an open PTY slave fd owned by `self`.
        let fd = unsafe { libc::dup(self.slave_fd) };
        assert!(fd >= 0, "dup(slave_fd) failed");
        // SAFETY: `fd` is freshly duplicated.
        Stdio::from(unsafe { File::from_raw_fd(fd) })
    }

    fn drain_until_exit(&mut self, child: &mut Child, timeout: Duration) -> (i32, Vec<u8>) {
        use std::os::fd::AsRawFd;
        let fd = self.master.as_raw_fd();
        let deadline = Instant::now() + timeout;
        let mut chunk = [0u8; 512];
        let mut exit_code = None;
        loop {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` points to stack `pollfd` of length 1.
            let rc = unsafe { libc::poll(&mut pfd, 1, 20) };
            if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
                let n = self.master.read(&mut chunk).unwrap_or(0);
                if n > 0 {
                    self.buffered.extend_from_slice(&chunk[..n]);
                    continue;
                }
            }
            if exit_code.is_none()
                && let Some(status) = child.try_wait().unwrap()
            {
                exit_code = Some(status.code().unwrap_or(1));
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            if exit_code.is_some() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "agent run timed out; buffered:\n{}",
                String::from_utf8_lossy(&self.buffered)
            );
        }
        (exit_code.unwrap(), std::mem::take(&mut self.buffered))
    }
}

impl Drop for PtyRunner {
    fn drop(&mut self) {
        // SAFETY: `self.slave_fd` was returned by `openpty` and closed once here.
        unsafe { libc::close(self.slave_fd) };
    }
}

#[test]
fn fresh_project_agent_run_edits_and_tests_via_broker_and_fake_llm() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }

    let _env_lock = ENV_LOCK.lock().unwrap();
    let (mla_bin, fake_llm_bin) = build_fixture_binaries();
    let devcroft_exe = Path::new(env!("CARGO_BIN_EXE_devcroft"));

    let pid = std::process::id();
    let scratch_raw = PathBuf::from(format!("/tmp/dc35-e2e-{pid}"));
    let _ = fs::remove_dir_all(&scratch_raw);
    fs::create_dir_all(&scratch_raw).unwrap();
    let scratch = scratch_raw.canonicalize().unwrap();

    let home = scratch.join("h");
    let xdg_cfg = scratch.join("c");
    let tool_dir = scratch.join("tools");
    let project = scratch.join("proj");
    let ctrl_project = scratch.join("ctrl");
    let fake_dir = scratch.join("fake");
    for d in [
        home.clone(),
        xdg_cfg.join("devcroft/agents"),
        tool_dir.clone(),
        project.join("src"),
        ctrl_project.clone(),
        fake_dir.clone(),
    ] {
        fs::create_dir_all(d).unwrap();
    }

    // Provider-supplied tool inside `tool_dir` verified by the project test script.
    let check_tool = tool_dir.join("project-check-tool");
    fs::write(
        &check_tool,
        "#!/bin/sh\ngrep -q \"hello fixed\" src/greeting.txt && echo \"TEST_PASSED\"\n",
    )
    .unwrap();
    fs::set_permissions(&check_tool, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(project.join("src/greeting.txt"), "hello broken\n").unwrap();
    let test_script = project.join("run_test.sh");
    fs::write(
        &test_script,
        "#!/bin/sh\nTOOL=\"$(command -v project-check-tool)\"\nexec sh \"$TOOL\"\n",
    )
    .unwrap();
    fs::set_permissions(&test_script, fs::Permissions::from_mode(0o755)).unwrap();

    let agent_sbx = format!("e2eagent{pid}");
    let ctrl_sbx = format!("e2ectrl{pid}");
    let mut cleanup = ScratchCleanup {
        sandboxes: vec![agent_sbx.clone(), ctrl_sbx.clone()],
        dir: scratch.clone(),
    };
    let _ = &mut cleanup;

    // Empty `[network] allow = []`: `api.openai.com` comes solely from the agent recipe.
    let manifest_toml =
        format!("[sandbox]\nname = {agent_sbx:?}\n\n[network]\ndefault = \"deny\"\nallow = []\n");
    fs::write(project.join("devcroft.toml"), &manifest_toml).unwrap();
    let (manifest, _) = parse_manifest(&manifest_toml).unwrap();

    let ctrl_toml =
        format!("[sandbox]\nname = {ctrl_sbx:?}\n\n[network]\ndefault = \"deny\"\nallow = []\n");
    fs::write(ctrl_project.join("devcroft.toml"), &ctrl_toml).unwrap();
    let (ctrl_manifest, _) = parse_manifest(&ctrl_toml).unwrap();

    // Serve `model-loop-agent` over local HTTPS as a validated user recipe.
    let mla_bytes = fs::read(mla_bin).unwrap();
    let mla_sha = sha256_hex(&mla_bytes);
    let tls = tls_fixture();
    let pkg_port = spawn_binary_https_server(&tls, "/model-loop-agent", mla_bytes);

    let host = HostPlatform::current().unwrap();
    let min_os = format!("{}.{}", host.os_version.major, host.os_version.minor);
    let libc_line = match host.linux_libc {
        Some(l) => format!("libc = \"{l}\"\n"),
        None => String::new(),
    };
    let recipe_toml = format!(
        r#"schema_version = 1
name = "fixture-mla"
version = "1.0.0"
default_auth = "api-key"
state_paths = [".fixture-mla"]
hosts = ["api.openai.com"]

[components]
model-loop-agent = "1.0.0"

[entrypoints]
interactive = [
  "bin/model-loop-agent",
  "--mode", "openai",
  "--model", "gpt-4o",
  "--prompt", "Fix greeting and run test",
  "--report-out", "report.json",
]

[auth.api-key.broker]
host = "api.openai.com"
header = "Authorization"
env = "OPENAI_API_KEY"
endpoint_env = "OPENAI_BASE_URL"
placeholder = "sk-phantom-{{}}"

[[platforms.{plat}.artifacts]]
layout = "single-binary"
dest = "bin/model-loop-agent"
url = "https://127.0.0.1:{pkg_port}/model-loop-agent"
sha256 = "sha256:{mla_sha}"
arch = "{arch}"
min_os = "{min_os}"
{libc_line}"#,
        plat = host.platform_id,
        arch = host.arch,
    );
    fs::write(
        xdg_cfg.join("devcroft/agents/fixture-mla.toml"),
        &recipe_toml,
    )
    .unwrap();
    fs::write(
        xdg_cfg.join("devcroft/config.toml"),
        "[agent]\nname = \"fixture-mla\"\nauth = \"api-key\"\n",
    )
    .unwrap();

    // Start fake-llm on host; broker redirects `api.openai.com` to it under `test-support`.
    let synthetic_key = "sk-synthetic-agent-35";
    let scenario_path = fake_dir.join("scenario.json");
    let port_file = fake_dir.join("port.txt");
    let ca_out = fake_dir.join("ca.pem");
    let record_out = fake_dir.join("transcript.json");
    let expected_tools = ["read_file", "edit_file", "run_command", "report_result"];
    let scenario = serde_json::json!({
        "protocol": "openai-chat-completions",
        "expected_auth": {
            "header": "Authorization",
            "expected_value": format!("Bearer {synthetic_key}"),
            "forbidden_values": ["sk-phantom-"],
        },
        "forbidden_in_prompt": [synthetic_key],
        "rules": [
            {
                "id": "turn5-finish",
                "match_last_role": "tool",
                "match_last_tool_name": "report_result",
                "match_last_tool_output_contains": "recorded",
                "expected_tools": expected_tools,
                "response": {"kind": "text", "content": "AGENT_RUN_FAKE_LLM_DONE"}
            },
            {
                "id": "turn4-report",
                "match_last_role": "tool",
                "match_last_tool_name": "run_command",
                "match_last_tool_output_contains": "TEST_PASSED",
                "expected_tools": expected_tools,
                "response": {
                    "kind": "tool_calls",
                    "calls": [{
                        "id": "m4",
                        "name": "report_result",
                        "arguments": {"summary": "edited and tested through agent run", "passed": true}
                    }]
                }
            },
            {
                "id": "turn3-test",
                "match_last_role": "tool",
                "match_last_tool_name": "edit_file",
                "match_last_tool_output_contains": "ok",
                "expected_tools": expected_tools,
                "response": {
                    "kind": "tool_calls",
                    "calls": [{
                        "id": "m3",
                        "name": "run_command",
                        "arguments": {"program": "sh", "args": ["run_test.sh"]}
                    }]
                }
            },
            {
                "id": "turn2-edit",
                "match_last_role": "tool",
                "match_last_tool_name": "read_file",
                "match_last_tool_output_contains": "hello broken",
                "expected_tools": expected_tools,
                "response": {
                    "kind": "tool_calls",
                    "calls": [{
                        "id": "m2",
                        "name": "edit_file",
                        "arguments": {
                            "path": "src/greeting.txt",
                            "old_text": "hello broken",
                            "new_text": "hello fixed"
                        }
                    }]
                }
            },
            {
                "id": "turn1-read",
                "match_last_role": "user",
                "match_contains": ["Fix greeting and run test"],
                "expected_tools": expected_tools,
                "response": {
                    "kind": "tool_calls",
                    "calls": [{
                        "id": "m1",
                        "name": "read_file",
                        "arguments": {"path": "src/greeting.txt"}
                    }]
                }
            }
        ]
    });
    fs::write(
        &scenario_path,
        serde_json::to_vec_pretty(&scenario).unwrap(),
    )
    .unwrap();

    let mut fake_child = Command::new(fake_llm_bin)
        .args([
            "--scenario",
            scenario_path.to_str().unwrap(),
            "--port-file",
            port_file.to_str().unwrap(),
            "--ca-out",
            ca_out.to_str().unwrap(),
            "--record-out",
            record_out.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let fake_port: u16 = loop {
        if port_file.is_file()
            && let Ok(text) = fs::read_to_string(&port_file)
            && let Ok(p) = text.trim().parse()
        {
            break p;
        }
        assert!(Instant::now() < deadline, "timed out waiting for fake-llm");
        thread::sleep(Duration::from_millis(20));
    };

    let upstream = format!("https://localhost:{fake_port}");
    let _env_guard = EnvGuard::set(&[
        ("HOME", Some(home.to_str().unwrap())),
        ("XDG_CONFIG_HOME", Some(xdg_cfg.to_str().unwrap())),
        ("DEVCROFT_KEEPER_EXE", Some(devcroft_exe.to_str().unwrap())),
        ("OPENAI_API_KEY", Some(synthetic_key)),
        ("DEVCROFT_TEST_BROKER_UPSTREAM", Some(&upstream)),
        ("DEVCROFT_TEST_BROKER_CA", Some(ca_out.to_str().unwrap())),
    ]);

    // Approve both test projects inside the isolated HOME trust store.
    for dir in [&project, &ctrl_project] {
        let loaded = devcroft::config::load_verified_at(dir).unwrap();
        devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    }

    let provider = ProjectToolProvider {
        tool_dir: tool_dir.clone(),
    };
    // 1. Control sandbox without an agent (for PATH comparison).
    let ctrl_outcome = up_with_provider(
        &ctrl_manifest,
        &ctrl_project,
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
    assert_eq!(ctrl_outcome, UpOutcome::Started);
    let ctrl_path_out = Command::new(devcroft_exe)
        .current_dir(&ctrl_project)
        .args(["exec", &ctrl_sbx, "--", "printenv", "PATH"])
        .output()
        .unwrap();
    assert!(ctrl_path_out.status.success());
    let ctrl_path = String::from_utf8_lossy(&ctrl_path_out.stdout)
        .trim()
        .to_owned();

    // 2. Agent sandbox with `[network] allow = []`, packaged user recipe downloaded & materialized.
    let user_cfg = load_user_config().unwrap();
    let catalog = Catalog::load().unwrap();
    let default_store = AgentStore::open_default().unwrap();
    let flags = AgentCliFlags::default();
    let mat_opts = MaterializeOptions {
        fetch_limits: FetchLimits::default(),
        extract_limits: ExtractLimits::default(),
        custom_roots: Some(tls.roots),
        host: Some(host),
    };
    let agent_outcome = up_with_provider(
        &manifest,
        &project,
        &UpOptions {
            recreate: false,
            skip_hooks: true,
            tools: None,
            credentials: &[],
            brokers: &[],
            agent: Some(&UpAgentOptions {
                flags: &flags,
                user_config: &user_cfg,
                catalog: &catalog,
                cwd: &project,
                manifest_sandbox_name: &agent_sbx,
                materialize_opts: mat_opts,
                store: Some(&default_store),
                credential_opts: None,
            }),
        },
        &provider,
    )
    .unwrap();
    assert_eq!(agent_outcome, UpOutcome::Started);

    // Check identical PATH, absent `model-loop-agent` on PATH, placeholder key in env.
    let agent_path_out = Command::new(devcroft_exe)
        .current_dir(&project)
        .args(["exec", &agent_sbx, "--", "printenv", "PATH"])
        .output()
        .unwrap();
    assert!(agent_path_out.status.success());
    let agent_path = String::from_utf8_lossy(&agent_path_out.stdout)
        .trim()
        .to_owned();
    let ctrl_runtime = devcroft::services::artifact_dir(&ctrl_project, &ctrl_sbx).join("runtime");
    let agent_runtime = devcroft::services::artifact_dir(&project, &agent_sbx).join("runtime");
    let ctrl_path_normalized = ctrl_path.replace(
        ctrl_runtime.to_str().unwrap(),
        agent_runtime.to_str().unwrap(),
    );
    assert_eq!(
        agent_path, ctrl_path_normalized,
        "PATH must not widen with agent"
    );

    let not_on_path = Command::new(devcroft_exe)
        .current_dir(&project)
        .args(["exec", &agent_sbx, "--", "model-loop-agent", "--help"])
        .output()
        .unwrap();
    assert!(!not_on_path.status.success());

    let env_out = Command::new(devcroft_exe)
        .current_dir(&project)
        .args(["exec", &agent_sbx, "--", "env"])
        .output()
        .unwrap();
    let env_str = String::from_utf8_lossy(&env_out.stdout);
    assert!(env_str.contains("OPENAI_API_KEY=sk-phantom-"), "{env_str}");
    assert!(
        !env_str.contains(synthetic_key),
        "real synthetic key leaked into sandbox env"
    );

    // Policy render shows `agent:fixture-mla` for api.openai.com, object dir, and sandbox HOME.
    let render_out = Command::new(devcroft_exe)
        .current_dir(&project)
        .args(["policy", "--render", &agent_sbx])
        .output()
        .unwrap();
    assert!(render_out.status.success());
    let render_txt = String::from_utf8_lossy(&render_out.stdout);
    let sandbox_home = devcroft::services::artifact_dir(&project, &agent_sbx).join("home");
    assert!(
        render_txt
            .lines()
            .any(|l| l.contains("api.openai.com") && l.contains("agent:fixture-mla")),
        "{render_txt}"
    );
    assert!(
        render_txt.lines().any(|l| {
            l.contains(&sandbox_home.to_string_lossy().into_owned())
                && l.contains("agent:fixture-mla")
        }),
        "{render_txt}"
    );

    // 3. Launch via `devcroft agent run` attached to a real openpty terminal.
    let mut pty = PtyRunner::open(24, 80);
    let mut run_child = {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new(devcroft_exe);
        cmd.args(["agent", "run", "--sandbox", &agent_sbx])
            .current_dir(&project)
            .stdin(pty.dup_stdio())
            .stdout(pty.dup_stdio())
            .stderr(pty.dup_stdio());
        // SAFETY: resets signals to `SIG_DFL` in freshly forked child before exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
        cmd.spawn().unwrap()
    };
    let (run_code, run_pty_bytes) = pty.drain_until_exit(&mut run_child, Duration::from_secs(30));

    let _ = fake_child.kill();
    let _ = fake_child.wait();
    let mut fake_err = String::new();
    if let Some(mut se) = fake_child.stderr.take() {
        let _ = se.read_to_string(&mut fake_err);
    }

    let run_output = String::from_utf8_lossy(&run_pty_bytes);
    assert_eq!(
        run_code, 0,
        "agent run failed ({run_code}):\n{run_output}\nfake-llm stderr:\n{fake_err}"
    );
    assert!(
        run_output.contains("AGENT_RUN_FAKE_LLM_DONE"),
        "missing completion marker in PTY output:\n{run_output}"
    );
    assert!(
        !run_pty_bytes.windows(5).any(|w| w == b"7501;"),
        "OSC-05 violated: devcroft fabricated OSC 7501 bytes in output:\n{run_output}"
    );

    assert_eq!(
        fs::read_to_string(project.join("src/greeting.txt")).unwrap(),
        "hello fixed\n"
    );
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(project.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["report"]["passed"].as_bool(), Some(true));

    let transcript: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&record_out).unwrap()).unwrap();
    assert_eq!(
        transcript["violations"].as_array().map(Vec::len),
        Some(0),
        "fake-llm recorded violations: {transcript}"
    );
    let reqs = transcript["requests"].as_array().unwrap();
    assert_eq!(reqs.len(), 5, "expected 5 turns, got {}", reqs.len());
    for req in reqs {
        assert_eq!(
            req["headers"]["authorization"].as_str(),
            Some(format!("Bearer {synthetic_key}").as_str())
        );
    }

    let paths = devcroft::lifecycle::StatePaths::new(&agent_sbx).unwrap();
    let proxy_log = fs::read_to_string(&paths.proxy_log).unwrap_or_default();
    let meta_txt = fs::read_to_string(&paths.meta).unwrap_or_default();
    assert!(!proxy_log.contains(synthetic_key));
    assert!(!meta_txt.contains(synthetic_key));
}
