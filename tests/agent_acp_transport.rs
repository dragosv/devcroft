//! `devcroft agent acp` transport (`add-agent-editor-acp` tasks 1.1 and 1.4),
//! against an in-process keeper: `stdout` carries the agent's bytes and
//! nothing of devcroft's (`T11`), a client's EOF ends the session's process
//! group after the grace period, and one client's disconnect leaves another
//! session running.
//!
//! `harness = false`, so this binary is also the packaged agent: the
//! recipe's ACP entrypoint runs it with `--acp-agent`, and the scenario
//! comes from `.acp-scenario` in the session's working directory, because
//! the ACP entrypoint takes no arguments from the user.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use devcroft::agent_package::{
    AgentStore, HostPlatform, RecipeSource, ResolvedRecipe, parse_recipe,
};
use devcroft::keeper::{Keeper, LocalSessionBackend};
use devcroft::lifecycle::{AgentMetaState, KEEPER_PROTOCOL_VERSION, Meta, RecordedAgent};
use sha2::{Digest, Sha256};

const DEVCROFT_BIN: &str = env!("CARGO_BIN_EXE_devcroft");
const AGENT_FLAG: &str = "--acp-agent";
const SLEEPER_FLAG: &str = "--acp-sleeper";

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some(AGENT_FLAG) => std::process::exit(run_agent()),
        Some(SLEEPER_FLAG) => {
            thread::sleep(Duration::from_secs(120));
            std::process::exit(0);
        }
        _ => {}
    }
    let filter = args.iter().skip(1).find(|a| !a.starts_with('-')).cloned();
    let tests: Vec<(&str, fn())> = vec![
        (
            "acp_stdout_carries_only_the_agents_bytes",
            test_clean_stdout,
        ),
        (
            "acp_eof_grace_ends_the_sessions_process_group",
            test_eof_grace,
        ),
        (
            "acp_one_client_leaving_keeps_the_other_session",
            test_two_sessions,
        ),
    ];
    let mut passed = 0usize;
    for (name, f) in tests {
        if let Some(ref pat) = filter
            && !name.contains(pat.as_str())
        {
            continue;
        }
        eprint!("test {name} ... ");
        f();
        eprintln!("ok");
        passed += 1;
    }
    eprintln!("agent_acp_transport: {passed} passed, 0 failed");
}

// ---------------------------------------------------------------------------
// The packaged agent
// ---------------------------------------------------------------------------

/// `echo`: copies stdin to stdout byte for byte, writes one line to stderr,
/// and exits 0 at EOF. `ignore-eof`: starts a child, which stays in the
/// session's process group, writes its own pid and the child's to
/// `.acp-pids`, then ignores EOF and sleeps.
fn run_agent() -> i32 {
    let scenario = fs::read_to_string(".acp-scenario").unwrap_or_default();
    match scenario.trim() {
        "echo" => {
            let _ = std::io::stderr().write_all(b"agent stderr line\n");
            let mut stdin = std::io::stdin();
            let mut stdout = std::io::stdout();
            let mut buf = [0u8; 4096];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => return 0,
                    Ok(n) => {
                        if stdout.write_all(&buf[..n]).is_err() || stdout.flush().is_err() {
                            return 1;
                        }
                    }
                }
            }
        }
        "ignore-eof" => {
            let exe = std::env::current_exe().unwrap();
            let mut child = Command::new(exe)
                .arg(SLEEPER_FLAG)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            fs::write(
                ".acp-pids",
                format!("{} {}\n", std::process::id(), child.id()),
            )
            .unwrap();
            let mut sink = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut sink);
            thread::sleep(Duration::from_secs(120));
            // Not reached in the test: the session's group is ended first.
            let _ = child.wait();
            0
        }
        other => {
            eprintln!("unknown scenario {other:?}");
            2
        }
    }
}

// ---------------------------------------------------------------------------
// Harness: a recorded sandbox served by an in-process keeper
// ---------------------------------------------------------------------------

struct Harness {
    root: PathBuf,
    home: PathBuf,
    xdg_config: PathBuf,
    project: PathBuf,
    sandbox_name: String,
}

impl Harness {
    fn start(tag: &str, scenario: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        // Short, under `/tmp`, so `control.sock` stays within macOS `SUN_LEN`.
        let raw = Path::new("/tmp").join(format!("dc-acp-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&raw);
        fs::create_dir_all(&raw).unwrap();
        let root = raw.canonicalize().unwrap();
        let home = root.join("h");
        let xdg_config = root.join("c");
        let project = root.join("p");
        fs::create_dir_all(xdg_config.join("devcroft/agents")).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join(".acp-scenario"), scenario).unwrap();
        let sandbox_name = format!("acp-{id}");
        let state_dir = home.join(".local/share/devcroft").join(&sandbox_name);
        fs::create_dir_all(&state_dir).unwrap();

        let host = HostPlatform::current().unwrap();
        let self_bytes = fs::read(std::env::current_exe().unwrap()).unwrap();
        let digest: String = Sha256::digest(&self_bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let libc_line = match host.linux_libc {
            Some(l) => format!("libc = \"{l}\"\n"),
            None => String::new(),
        };
        let min_os = format!("{}.{}", host.os_version.major, host.os_version.minor);
        let recipe_toml = format!(
            r#"schema_version = 1
name = "acp-agent"
version = "1.0.0"
acp = true
default_auth = "no-auth"
state_paths = [".acp-agent"]
hosts = []

[components]
acp-agent = "1.0.0"

[entrypoints]
interactive = ["bin/acp-agent"]
acp = ["bin/acp-agent", "{AGENT_FLAG}"]

[auth.no-auth]
platforms = ["{plat}"]

[[platforms.{plat}.artifacts]]
layout = "single-binary"
dest = "bin/acp-agent"
url = "https://example.invalid/acp-agent"
sha256 = "sha256:{digest}"
arch = "{arch}"
min_os = "{min_os}"
{libc_line}"#,
            plat = host.platform_id,
            arch = host.arch,
        );
        let recipe_path = xdg_config.join("devcroft/agents/acp-agent.toml");
        fs::write(&recipe_path, &recipe_toml).unwrap();
        let loaded = parse_recipe(&recipe_toml, RecipeSource::User(recipe_path.clone())).unwrap();
        let resolved: ResolvedRecipe = loaded.resolve(&host.platform_id, Some("no-auth")).unwrap();
        let object_id = resolved.object_id();
        let recipe_digest = resolved.recipe_digest();

        let store = AgentStore::open_at(home.join(".local/share/devcroft-artifacts/agents"));
        let content_bin = store.root().join(&object_id).join("content/bin");
        fs::create_dir_all(&content_bin).unwrap();
        let exe = content_bin.join("acp-agent");
        fs::write(&exe, &self_bytes).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&content_bin, fs::Permissions::from_mode(0o555)).unwrap();

        fs::write(
            project.join("devcroft.toml"),
            format!("[sandbox]\nname = {sandbox_name:?}\n"),
        )
        .unwrap();
        let recorded = RecordedAgent {
            recipe: "acp-agent".to_string(),
            requested_version: None,
            resolved_version: "1.0.0".to_string(),
            resolved_recipe: resolved,
            auth_mode: "no-auth".to_string(),
            source: RecipeSource::User(recipe_path).display_label(),
            selection_provenance: "[agent]".to_string(),
            protocol_version: 1,
            object_id: object_id.clone(),
            recipe_digest,
        };
        let mut meta: Meta = serde_json::from_value(serde_json::json!({
            "project_root": project.to_string_lossy(),
            "env_fingerprint": "acp-fp",
            "resolved_backend": "seatbelt",
            "keeper_protocol_version": KEEPER_PROTOCOL_VERSION,
        }))
        .expect("a minimal Meta deserializes");
        meta.agent_object_id = Some(object_id);
        meta.agent_state = AgentMetaState::Selected(Box::new(recorded));
        meta.mode1_recipes = BTreeMap::new();
        fs::write(
            state_dir.join("meta.json"),
            serde_json::to_vec_pretty(&meta).unwrap(),
        )
        .unwrap();

        fs::write(
            state_dir.join("keeper.pid"),
            format!("{} 0", std::process::id()),
        )
        .unwrap();
        let listener = UnixListener::bind(state_dir.join("control.sock")).unwrap();
        thread::spawn(move || {
            let _ = Keeper::new(listener, Arc::new(LocalSessionBackend)).serve();
        });
        Self {
            root,
            home,
            xdg_config,
            project,
            sandbox_name,
        }
    }

    /// `devcroft agent acp` as an editor runs it: piped stdio, from the
    /// project, with the sandbox named.
    fn spawn_acp(&self) -> Child {
        Command::new(DEVCROFT_BIN)
            .args(["agent", "acp", "--sandbox", &self.sandbox_name])
            .current_dir(&self.project)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        chmod_writable(&self.root);
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn chmod_writable(path: &Path) {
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
                chmod_writable(&entry.path());
            }
        }
    }
}

fn wait_with_deadline(child: &mut Child, limit: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        thread::sleep(Duration::from_millis(50));
    }
    None
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that `pid` exists and may be signalled.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Reads exactly `n` bytes from `r`, panicking on EOF.
fn read_exactly(r: &mut impl Read, n: usize) -> Vec<u8> {
    let mut out = vec![0u8; n];
    r.read_exact(&mut out).expect("agent output");
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// `T11`: what the client writes comes back from the agent unchanged,
/// including an OSC sequence and invalid UTF-8, and devcroft adds nothing
/// to `stdout`; the agent's own stderr reaches `stderr`.
fn test_clean_stdout() {
    let h = Harness::start("clean", "echo");
    let mut child = h.spawn_acp();
    let payload: &[u8] =
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n\x1b]7501;?\x1b\\\xff\xfe\n";
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(payload).unwrap();
    drop(stdin);
    let status = wait_with_deadline(&mut child, Duration::from_secs(20)).expect("agent acp exits");
    let mut out = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!(status.code(), Some(0), "stderr: {err}");
    assert_eq!(
        out, payload,
        "stdout must carry exactly the agent's bytes; stderr: {err}"
    );
    assert!(err.contains("agent stderr line"), "{err}");
}

/// A client that closes `stdin` while the agent ignores it: after the grace
/// period `agent acp` ends the session, and nothing remains in its process
/// group, including a child the agent started there.
fn test_eof_grace() {
    let h = Harness::start("eof", "ignore-eof");
    let mut child = h.spawn_acp();
    let pids_file = h.project.join(".acp-pids");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !pids_file.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    let pids = fs::read_to_string(&pids_file).expect("agent wrote its pids");
    let pids: Vec<i32> = pids
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    assert!(pids.iter().all(|&p| alive(p)), "{pids:?}");
    let started = Instant::now();
    drop(child.stdin.take());
    let status = wait_with_deadline(&mut child, Duration::from_secs(20)).expect("agent acp exits");
    let took = started.elapsed();
    assert_eq!(status.code(), Some(128 + libc::SIGTERM), "{status:?}");
    assert!(
        took >= devcroft::agent_package::ACP_EOF_GRACE,
        "ended before the grace period: {took:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while pids.iter().any(|&p| alive(p)) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        pids.iter().all(|&p| !alive(p)),
        "the session's process group outlived the client: {pids:?}"
    );
}

/// Two clients on one sandbox; killing one leaves the other's session
/// answering.
fn test_two_sessions() {
    let h = Harness::start("two", "echo");
    let mut first = h.spawn_acp();
    let mut second = h.spawn_acp();
    let mut first_in = first.stdin.take().unwrap();
    let mut first_out = first.stdout.take().unwrap();
    first_in.write_all(b"one\n").unwrap();
    assert_eq!(read_exactly(&mut first_out, 4), b"one\n");
    let mut second_in = second.stdin.take().unwrap();
    let mut second_out = second.stdout.take().unwrap();
    second_in.write_all(b"two\n").unwrap();
    assert_eq!(read_exactly(&mut second_out, 4), b"two\n");

    first.kill().unwrap();
    first.wait().unwrap();
    thread::sleep(Duration::from_millis(500));
    second_in.write_all(b"still\n").unwrap();
    assert_eq!(read_exactly(&mut second_out, 6), b"still\n");
    drop(second_in);
    let status =
        wait_with_deadline(&mut second, Duration::from_secs(20)).expect("second agent acp exits");
    assert_eq!(status.code(), Some(0));
}
