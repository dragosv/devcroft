//! Qualification suite exercising `support-osc7501-terminal` cases
//! `T01`–`T10`, `T12`, and `OSC-05` through `devcroft agent run` (`add-agent-packages` 3.4).
//!
//! Uses `harness = false` in `Cargo.toml` so the same compiled binary can act as
//! a noiseless packaged agent binary materialized in a `0o555` agent store
//! object (`$HOME/.local/share/devcroft-artifacts/agents/<object_id>/content/bin/osc-agent`),
//! launched by absolute path over `devcroft agent run`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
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
const AGENT_MODE_FLAG: &str = "--agent-osc7501";

const QUERY_ST: &[u8] = b"\x1b]7501;?\x1b\\";
const QUERY_BEL: &[u8] = b"\x1b]7501;?\x07";
const REPLY_ST: &[u8] =
    b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\";
const REPLY_BEL: &[u8] =
    b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x07";

const REPORT_WORKING: &[u8] = b"\x1b]7501;state=working:app=claude-code:progress=40\x1b\\";
const REPORT_BLOCKED: &[u8] = b"\x1b]7501;state=blocked:kind=permission:id=a/b:msg=QXBwbHk/\x07";
const REPORT_DONE: &[u8] = b"\x1b]7501;state=done:app=fx\x1b\\";
const REPORT_CLEAR: &[u8] = b"\x1b]7501;state=clear\x1b\\";
const REPORT_UNKNOWN: &[u8] = b"\x1b]7501;state=working:app=fx:x_custom=1:future=opaque\x1b\\";

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|a| a == AGENT_MODE_FLAG) {
        let scenario = args
            .get(2)
            .map(String::as_str)
            .expect("agent mode requires scenario name");
        std::process::exit(run_packaged_agent(&args, scenario));
    }

    let filter = args.iter().skip(1).find(|a| !a.starts_with('-')).cloned();
    let tests: Vec<(&str, fn())> = vec![
        (
            "agent_run_t01_t02_t05_immediate_query_no_newline_reply_and_reports",
            test_agent_run_t01_t02_t05,
        ),
        ("agent_run_t03_fragmented_frames", test_agent_run_t03),
        ("agent_run_t04_coalesced_buffer", test_agent_run_t04),
        (
            "agent_run_t06_t07_osc05_no_fabricated_reply_identity_or_state",
            test_agent_run_t06_t07_osc05,
        ),
        (
            "agent_run_t08_concurrent_sessions_isolated",
            test_agent_run_t08_concurrent,
        ),
        (
            "agent_run_t09_unknown_fields_and_t10_reconnect_isolation",
            test_agent_run_t09_t10,
        ),
        (
            "agent_run_t12_pty_size_and_absolute_path",
            test_agent_run_t12_pty_and_abspath,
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
    eprintln!("agent_osc7501: {passed} passed, 0 failed");
}

// ---------------------------------------------------------------------------
// Packaged agent personality (invoked by `devcroft agent run`)
// ---------------------------------------------------------------------------

fn enable_raw_fd(fd: libc::c_int) -> io::Result<libc::termios> {
    // SAFETY: `termios` is POD and zeroed before `tcgetattr`.
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open and `&mut orig` points to valid stack memory.
    if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut raw = orig;
    // SAFETY: `raw` is a valid initialized `termios`.
    unsafe { libc::cfmakeraw(&mut raw) };
    // SAFETY: applies raw mode to PTY slave fd 0.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(orig)
}

fn read_until_deadline(fd: libc::c_int, stop_at: Option<&[u8]>, timeout_ms: i32) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        if let Some(marker) = stop_at
            && buf.ends_with(marker)
        {
            break;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to a valid `pollfd` on stack with length 1.
        let rc = unsafe { libc::poll(&mut pfd, 1, rem.as_millis().min(200) as libc::c_int) };
        if rc <= 0 {
            continue;
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            break;
        }
        if (pfd.revents & libc::POLLIN) != 0 {
            // SAFETY: `chunk` is a valid stack buffer of 256 bytes.
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
            if n <= 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n as usize]);
        } else if (pfd.revents & libc::POLLHUP) != 0 {
            break;
        }
    }
    buf
}

fn run_packaged_agent(args: &[String], scenario: &str) -> i32 {
    let orig = enable_raw_fd(libc::STDIN_FILENO).expect("agent raw mode on PTY");
    let mut stdout = io::stdout();
    let code = match scenario {
        "t01_t02_t05" => {
            stdout.write_all(QUERY_ST).unwrap();
            stdout.flush().unwrap();
            let reply = read_until_deadline(libc::STDIN_FILENO, Some(b"\x1b\\"), 5_000);
            assert_eq!(reply, REPLY_ST, "unexpected reply: {reply:?}");
            stdout.write_all(REPORT_WORKING).unwrap();
            stdout.write_all(REPORT_BLOCKED).unwrap();
            stdout.write_all(REPORT_DONE).unwrap();
            stdout.write_all(REPORT_CLEAR).unwrap();
            stdout.flush().unwrap();
            0
        }
        "t03_frag" => {
            for part in QUERY_ST.chunks(2) {
                stdout.write_all(part).unwrap();
                stdout.flush().unwrap();
                thread::sleep(Duration::from_millis(4));
            }
            let reply = read_until_deadline(libc::STDIN_FILENO, Some(b"\x1b\\"), 5_000);
            assert_eq!(reply, REPLY_ST, "fragmented reply mismatch: {reply:?}");
            let mut combined = Vec::new();
            combined.extend_from_slice(REPORT_WORKING);
            combined.extend_from_slice(REPORT_BLOCKED);
            for part in combined.chunks(3) {
                stdout.write_all(part).unwrap();
                stdout.flush().unwrap();
                thread::sleep(Duration::from_millis(2));
            }
            0
        }
        "t04_coalesced" => {
            let mut single = Vec::new();
            single.extend_from_slice(b"before\n");
            single.extend_from_slice(REPORT_WORKING);
            single.extend_from_slice(b"mid ");
            single.extend_from_slice(REPORT_DONE);
            single.extend_from_slice(b"after\n");
            stdout.write_all(&single).unwrap();
            stdout.flush().unwrap();
            0
        }
        "t06_silent" => {
            stdout.write_all(QUERY_ST).unwrap();
            stdout.flush().unwrap();
            let got = read_until_deadline(libc::STDIN_FILENO, None, 350);
            assert!(
                got.is_empty(),
                "silent terminal must yield no bytes: {got:?}"
            );
            stdout.write_all(b"SILENT_OK\n").unwrap();
            stdout.flush().unwrap();
            0
        }
        "t07_plain_zero" => {
            thread::sleep(Duration::from_millis(200));
            stdout.write_all(b"PLAIN_ZERO\n").unwrap();
            stdout.flush().unwrap();
            0
        }
        "t07_plain_nonzero" => {
            thread::sleep(Duration::from_millis(100));
            stdout.write_all(b"PLAIN_NONZERO\n").unwrap();
            stdout.flush().unwrap();
            7
        }
        "t08_alpha" | "t08_beta" => {
            let tag = scenario.strip_prefix("t08_").unwrap();
            stdout
                .write_all(format!("\x1b]7501;?;tag={tag}\x1b\\").as_bytes())
                .unwrap();
            stdout.flush().unwrap();
            let reply = read_until_deadline(libc::STDIN_FILENO, Some(b"\x1b\\"), 5_000);
            let expected = format!("\x1b]7501;?:tag={tag}\x1b\\");
            assert_eq!(
                reply,
                expected.as_bytes(),
                "{tag} got cross-session reply: {reply:?}"
            );
            stdout
                .write_all(format!("\x1b]7501;state=working:app={tag}\x1b\\").as_bytes())
                .unwrap();
            stdout.flush().unwrap();
            0
        }
        "t09_unknown" => {
            stdout.write_all(REPORT_UNKNOWN).unwrap();
            stdout.flush().unwrap();
            0
        }
        "t10_first" => {
            stdout.write_all(QUERY_ST).unwrap();
            stdout.flush().unwrap();
            let reply = read_until_deadline(libc::STDIN_FILENO, Some(b"\x1b\\"), 5_000);
            assert_eq!(reply, REPLY_ST);
            stdout
                .write_all(b"\x1b]7501;state=done:id=first\x1b\\")
                .unwrap();
            stdout.flush().unwrap();
            0
        }
        "t10_second" => {
            let pre = read_until_deadline(libc::STDIN_FILENO, None, 200);
            assert!(pre.is_empty(), "reused session bytes: {pre:?}");
            stdout.write_all(QUERY_BEL).unwrap();
            stdout.flush().unwrap();
            let reply = read_until_deadline(libc::STDIN_FILENO, Some(b"\x07"), 5_000);
            assert_eq!(reply, REPLY_BEL);
            stdout
                .write_all(b"\x1b]7501;state=idle:id=second\x07")
                .unwrap();
            stdout.flush().unwrap();
            0
        }
        "t12_pty_meta" => {
            let mut ws = libc::winsize {
                ws_row: 0,
                ws_col: 0,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: `ws` is a valid initialized `libc::winsize` buffer on stack.
            let rc = unsafe { libc::ioctl(libc::STDIN_FILENO, libc::TIOCGWINSZ, &mut ws) };
            assert_eq!(rc, 0, "TIOCGWINSZ failed on agent run PTY");
            let argv0 = args.first().map(String::as_str).unwrap_or("");
            let line = format!("ARGV0={argv0} ROWS={} COLS={}\n", ws.ws_row, ws.ws_col);
            stdout.write_all(line.as_bytes()).unwrap();
            stdout.flush().unwrap();
            0
        }
        other => panic!("unknown OSC 7501 agent scenario: {other}"),
    };
    // SAFETY: `orig` is the saved termios for open `STDIN_FILENO`.
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig) };
    code
}

// ---------------------------------------------------------------------------
// Test harness for driving `devcroft agent run` with a real terminal PTY
// ---------------------------------------------------------------------------

struct AgentRunHarness {
    root: PathBuf,
    home: PathBuf,
    xdg_config: PathBuf,
    project: PathBuf,
    sandbox_name: String,
    log_path: PathBuf,
    expected_exe: PathBuf,
    _keeper: thread::JoinHandle<()>,
}

impl AgentRunHarness {
    fn start(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        // Keep paths short under `/tmp` so `control.sock` stays well within macOS `SUN_LEN`.
        let root_raw = Path::new("/tmp").join(format!("dc-ao-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&root_raw);
        fs::create_dir_all(&root_raw).unwrap();
        let root = root_raw.canonicalize().unwrap();

        let home = root.join("h");
        let xdg_config = root.join("c");
        let project = root.join("p");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(xdg_config.join("devcroft/agents")).unwrap();
        fs::create_dir_all(&project).unwrap();

        let sandbox_name = format!("aosc-{id}");
        let state_dir = home.join(".local/share/devcroft").join(&sandbox_name);
        fs::create_dir_all(&state_dir).unwrap();

        // Populate agent store object `<store_root>/<object_id>/content/bin/osc-agent` with self.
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
name = "osc-agent"
version = "1.0.0"
default_auth = "no-auth"
state_paths = [".osc-agent"]
hosts = []

[components]
osc-agent = "1.0.0"

[entrypoints]
interactive = ["bin/osc-agent", "{AGENT_MODE_FLAG}"]

[auth.no-auth]
platforms = ["{plat}"]

[[platforms.{plat}.artifacts]]
layout = "single-binary"
dest = "bin/osc-agent"
url = "https://example.invalid/osc-agent"
sha256 = "sha256:{digest}"
arch = "{arch}"
min_os = "{min_os}"
{libc_line}"#,
            plat = host.platform_id,
            arch = host.arch,
        );
        let recipe_path = xdg_config.join("devcroft/agents/osc-agent.toml");
        fs::write(&recipe_path, &recipe_toml).unwrap();
        let loaded = parse_recipe(&recipe_toml, RecipeSource::User(recipe_path.clone())).unwrap();
        let resolved: ResolvedRecipe = loaded.resolve(&host.platform_id, Some("no-auth")).unwrap();
        let object_id = resolved.object_id();
        let recipe_digest = resolved.recipe_digest();

        let store = AgentStore::open_at(home.join(".local/share/devcroft-artifacts/agents"));
        let content_bin = store.root().join(&object_id).join("content/bin");
        fs::create_dir_all(&content_bin).unwrap();
        let expected_exe = content_bin.join("osc-agent");
        fs::write(&expected_exe, &self_bytes).unwrap();
        fs::set_permissions(&expected_exe, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&content_bin, fs::Permissions::from_mode(0o555)).unwrap();

        fs::write(
            project.join("devcroft.toml"),
            format!("[sandbox]\nname = {sandbox_name:?}\n"),
        )
        .unwrap();

        let recorded = RecordedAgent {
            recipe: "osc-agent".to_string(),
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
        let meta = Meta {
            mise_object_id: None,
            pixi_object_id: None,
            project_root: project.to_string_lossy().into_owned(),
            provider: None,
            network_isolated: None,
            declared_ports: Vec::new(),
            service_port_bindings: Vec::new(),
            env_fingerprint: "osc-agent-fp".to_string(),
            read_only_grants: vec![],
            resolved_backend: "seatbelt".to_string(),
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
            agent_object_id: Some(object_id),
            agent_state: AgentMetaState::Selected(Box::new(recorded)),
            mode1_recipes: BTreeMap::new(),
            keeper_protocol_version: KEEPER_PROTOCOL_VERSION,
            agent_stripped_runtime_env: vec![],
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
        fs::write(
            state_dir.join("meta.json"),
            serde_json::to_vec_pretty(&meta).unwrap(),
        )
        .unwrap();

        let socket = state_dir.join("control.sock");
        let pidfile = state_dir.join("keeper.pid");
        let log_path = state_dir.join("keeper.log");
        fs::write(&pidfile, format!("{} 0", std::process::id())).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let _keeper = thread::spawn(move || {
            let _ = Keeper::new(listener, Arc::new(LocalSessionBackend)).serve();
        });

        Self {
            root,
            home,
            xdg_config,
            project,
            sandbox_name,
            log_path,
            expected_exe,
            _keeper,
        }
    }

    fn spawn_agent_run(&self, pty_slave: libc::c_int, scenario: &str) -> Child {
        use std::os::unix::process::CommandExt;
        let dup_stdio = || -> Stdio {
            // SAFETY: `pty_slave` is an open PTY slave descriptor owned by `TerminalDriver`.
            let fd = unsafe { libc::dup(pty_slave) };
            assert!(fd >= 0, "dup(pty_slave) failed");
            // SAFETY: `fd` is a freshly duplicated owned descriptor.
            Stdio::from(unsafe { File::from_raw_fd(fd) })
        };
        let mut cmd = Command::new(DEVCROFT_BIN);
        cmd.args([
            "agent",
            "run",
            "--sandbox",
            &self.sandbox_name,
            "--",
            scenario,
        ])
        .current_dir(&self.project)
        .env("HOME", &self.home)
        .env("XDG_CONFIG_HOME", &self.xdg_config)
        .stdin(dup_stdio())
        .stdout(dup_stdio())
        .stderr(dup_stdio());
        // SAFETY: `libc::signal(..., SIG_DFL)` is async-signal-safe in `pre_exec`.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
        cmd.spawn().unwrap()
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

impl Drop for AgentRunHarness {
    fn drop(&mut self) {
        chmod_recursive_writable(&self.root);
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct TerminalDriver {
    master: File,
    slave_fd: libc::c_int,
    buffered: Vec<u8>,
}

impl TerminalDriver {
    fn with_size(rows: u16, cols: u16) -> Self {
        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `master_fd`/`slave_fd` point to stack ints and `ws` is a valid `winsize`.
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
        // SAFETY: `master_fd` was returned by `openpty` and ownership transfers to `File`.
        let master = unsafe { File::from_raw_fd(master_fd) };
        Self {
            master,
            slave_fd,
            buffered: Vec::new(),
        }
    }

    fn new() -> Self {
        Self::with_size(24, 80)
    }

    fn read_until(&mut self, needle: &[u8], timeout: Duration) -> Vec<u8> {
        use std::os::fd::AsRawFd;
        let fd = self.master.as_raw_fd();
        let deadline = Instant::now() + timeout;
        let mut chunk = [0u8; 512];
        loop {
            if let Some(pos) = find_subslice(&self.buffered, needle) {
                let end = pos + needle.len();
                return self.buffered.drain(..end).collect();
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for {needle:?}; buffered={:?}",
                String::from_utf8_lossy(&self.buffered)
            );
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` is initialized stack memory of length 1.
            let rc = unsafe { libc::poll(&mut pfd, 1, rem.as_millis().min(100) as libc::c_int) };
            if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
                let n = self.master.read(&mut chunk).unwrap_or(0);
                if n > 0 {
                    self.buffered.extend_from_slice(&chunk[..n]);
                }
            }
        }
    }

    fn write_all(&mut self, data: &[u8]) {
        self.master.write_all(data).unwrap();
        self.master.flush().unwrap();
    }

    fn write_fragmented(&mut self, data: &[u8], chunk_size: usize) {
        for part in data.chunks(chunk_size) {
            self.master.write_all(part).unwrap();
            self.master.flush().unwrap();
            thread::sleep(Duration::from_millis(3));
        }
    }

    fn drain_until_child_exits(&mut self, child: &mut Child, timeout: Duration) -> (i32, Vec<u8>) {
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
            // SAFETY: `pfd` is initialized stack memory of length 1.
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
                thread::sleep(Duration::from_millis(30));
                continue;
            }
            if exit_code.is_some() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "child did not exit in time; buffered={:?}",
                String::from_utf8_lossy(&self.buffered)
            );
        }
        (exit_code.unwrap(), std::mem::take(&mut self.buffered))
    }
}

impl Drop for TerminalDriver {
    fn drop(&mut self) {
        // SAFETY: `slave_fd` was opened by `openpty` and is closed once here.
        unsafe { libc::close(self.slave_fd) };
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---------------------------------------------------------------------------
// agent run OSC 7501 qualification cases (T01-T10, T12, OSC-05)
// ---------------------------------------------------------------------------

fn test_agent_run_t01_t02_t05() {
    let sb = AgentRunHarness::start("t01");
    let mut term = TerminalDriver::new();
    let mut child = sb.spawn_agent_run(term.slave_fd, "t01_t02_t05");

    let q = term.read_until(QUERY_ST, Duration::from_secs(5));
    assert_eq!(q, QUERY_ST);
    // Reply ends without newline (`T02`).
    term.write_all(REPLY_ST);

    let (code, rest) = term.drain_until_child_exits(&mut child, Duration::from_secs(5));
    assert_eq!(code, 0, "rest={:?}", String::from_utf8_lossy(&rest));

    let mut expected = Vec::new();
    expected.extend_from_slice(REPORT_WORKING);
    expected.extend_from_slice(REPORT_BLOCKED);
    expected.extend_from_slice(REPORT_DONE);
    expected.extend_from_slice(REPORT_CLEAR);
    assert_eq!(rest, expected);
    assert!(
        !sb.log_path.exists(),
        "agent run PTY bytes must never be written to keeper.log"
    );
}

fn test_agent_run_t03() {
    let sb = AgentRunHarness::start("t03");
    let mut term = TerminalDriver::new();
    let mut child = sb.spawn_agent_run(term.slave_fd, "t03_frag");

    let q = term.read_until(QUERY_ST, Duration::from_secs(5));
    assert_eq!(q, QUERY_ST);
    term.write_fragmented(REPLY_ST, 3);

    let (code, rest) = term.drain_until_child_exits(&mut child, Duration::from_secs(5));
    assert_eq!(code, 0);
    let mut expected = Vec::new();
    expected.extend_from_slice(REPORT_WORKING);
    expected.extend_from_slice(REPORT_BLOCKED);
    assert_eq!(rest, expected);
}

fn test_agent_run_t04() {
    let sb = AgentRunHarness::start("t04");
    let mut term = TerminalDriver::new();
    let mut child = sb.spawn_agent_run(term.slave_fd, "t04_coalesced");

    let (code, out) = term.drain_until_child_exits(&mut child, Duration::from_secs(5));
    assert_eq!(code, 0);
    let mut expected = Vec::new();
    expected.extend_from_slice(b"before\n");
    expected.extend_from_slice(REPORT_WORKING);
    expected.extend_from_slice(b"mid ");
    expected.extend_from_slice(REPORT_DONE);
    expected.extend_from_slice(b"after\n");
    assert_eq!(out, expected);
}

fn test_agent_run_t06_t07_osc05() {
    let sb = AgentRunHarness::start("t06");
    let mut term = TerminalDriver::new();
    let mut child = sb.spawn_agent_run(term.slave_fd, "t06_silent");
    let q = term.read_until(QUERY_ST, Duration::from_secs(5));
    assert_eq!(q, QUERY_ST);
    // Silent terminal: reply nothing (`T06`).
    let (code, rest) = term.drain_until_child_exits(&mut child, Duration::from_secs(5));
    assert_eq!(code, 0);
    assert_eq!(rest, b"SILENT_OK\n");

    // `T07` & `OSC-05`: neither exit 0 nor non-zero exit nor silence synthesizes OSC 7501 bytes.
    let mut term_zero = TerminalDriver::new();
    let mut c_zero = sb.spawn_agent_run(term_zero.slave_fd, "t07_plain_zero");
    let (code_z, out_z) = term_zero.drain_until_child_exits(&mut c_zero, Duration::from_secs(5));
    assert_eq!(code_z, 0);
    assert_eq!(out_z, b"PLAIN_ZERO\n");
    assert!(!out_z.windows(5).any(|w| w == b"7501;"));

    let mut term_nz = TerminalDriver::new();
    let mut c_nz = sb.spawn_agent_run(term_nz.slave_fd, "t07_plain_nonzero");
    let (code_nz, out_nz) = term_nz.drain_until_child_exits(&mut c_nz, Duration::from_secs(5));
    assert_eq!(code_nz, 7);
    assert_eq!(out_nz, b"PLAIN_NONZERO\n");
    assert!(!out_nz.windows(5).any(|w| w == b"7501;"));
}

fn test_agent_run_t08_concurrent() {
    let sb = AgentRunHarness::start("t08");
    let mut term_a = TerminalDriver::new();
    let mut term_b = TerminalDriver::new();
    let mut child_a = sb.spawn_agent_run(term_a.slave_fd, "t08_alpha");
    let mut child_b = sb.spawn_agent_run(term_b.slave_fd, "t08_beta");

    assert_eq!(
        term_a.read_until(b"\x1b]7501;?;tag=alpha\x1b\\", Duration::from_secs(5)),
        b"\x1b]7501;?;tag=alpha\x1b\\"
    );
    assert_eq!(
        term_b.read_until(b"\x1b]7501;?;tag=beta\x1b\\", Duration::from_secs(5)),
        b"\x1b]7501;?;tag=beta\x1b\\"
    );

    term_b.write_all(b"\x1b]7501;?:tag=beta\x1b\\");
    term_a.write_all(b"\x1b]7501;?:tag=alpha\x1b\\");

    let (code_a, out_a) = term_a.drain_until_child_exits(&mut child_a, Duration::from_secs(5));
    let (code_b, out_b) = term_b.drain_until_child_exits(&mut child_b, Duration::from_secs(5));
    assert_eq!(code_a, 0);
    assert_eq!(code_b, 0);
    assert_eq!(out_a, b"\x1b]7501;state=working:app=alpha\x1b\\");
    assert_eq!(out_b, b"\x1b]7501;state=working:app=beta\x1b\\");
}

fn test_agent_run_t09_t10() {
    let sb = AgentRunHarness::start("t09");
    let mut term = TerminalDriver::new();
    let mut child = sb.spawn_agent_run(term.slave_fd, "t09_unknown");
    let (code, out) = term.drain_until_child_exits(&mut child, Duration::from_secs(5));
    assert_eq!(code, 0);
    assert_eq!(out, REPORT_UNKNOWN);

    let mut term1 = TerminalDriver::new();
    let mut c1 = sb.spawn_agent_run(term1.slave_fd, "t10_first");
    assert_eq!(term1.read_until(QUERY_ST, Duration::from_secs(5)), QUERY_ST);
    term1.write_all(REPLY_ST);
    let (code1, out1) = term1.drain_until_child_exits(&mut c1, Duration::from_secs(5));
    assert_eq!(code1, 0);
    assert_eq!(out1, b"\x1b]7501;state=done:id=first\x1b\\");

    let mut term2 = TerminalDriver::new();
    let mut c2 = sb.spawn_agent_run(term2.slave_fd, "t10_second");
    assert_eq!(
        term2.read_until(QUERY_BEL, Duration::from_secs(5)),
        QUERY_BEL
    );
    term2.write_all(REPLY_BEL);
    let (code2, out2) = term2.drain_until_child_exits(&mut c2, Duration::from_secs(5));
    assert_eq!(code2, 0);
    assert_eq!(out2, b"\x1b]7501;state=idle:id=second\x07");
}

fn test_agent_run_t12_pty_and_abspath() {
    let sb = AgentRunHarness::start("t12");
    let mut term = TerminalDriver::with_size(33, 111);
    let mut child = sb.spawn_agent_run(term.slave_fd, "t12_pty_meta");
    let (code, out) = term.drain_until_child_exits(&mut child, Duration::from_secs(5));
    assert_eq!(code, 0);
    let text = String::from_utf8_lossy(&out);
    let expected_exe = sb.expected_exe.to_string_lossy().into_owned();
    assert!(
        text.contains(&format!("ARGV0={expected_exe} ")) && text.contains("ROWS=33 COLS=111"),
        "unexpected T12 output: {text:?}"
    );
}
