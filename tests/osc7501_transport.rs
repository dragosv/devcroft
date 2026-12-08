//! Qualification suite for `support-osc7501-terminal` (`T01`–`T10`, `T12`,
//! Task 2.1 local terminal safety, Task 2.2 `devcroft logs` escaping vs piped
//! output). Uses `harness = false` in `Cargo.toml` so the same binary can act
//! as a noiseless synthetic OSC 7501 agent without any libtest header bytes.
//!
//! Pinned upstream reference fixtures:
//! - `herdrdev/herdr-core`: `23bae62a2c6e7d8f8580b56f5f8cbe0b882e5c46`
//!   (`crates/herdr-core/src/status.rs`, `crates/ghostty-vt/src/tests.rs`)
//! - `ghostty-org/ghostty`: `1e5cdb865807abc990181efb8ebfa9122955cce2`
//!   (`src/terminal/osc/parsers/program_status.zig`)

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

use devcroft::keeper::{Keeper, LocalSessionBackend};
use devcroft::ssh;
use russh::ChannelMsg;
use russh::client;
use russh::keys::key::PrivateKeyWithHashAlg;
use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, PrivateKey, PublicKey};

const DEVCROFT_BIN: &str = env!("CARGO_BIN_EXE_devcroft");
const SCENARIO_ENV: &str = "DEVCROFT_OSC7501_SCENARIO";
const DATA_ENV: &str = "DEVCROFT_OSC7501_DATA";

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
    if let Ok(scenario) = std::env::var(SCENARIO_ENV) {
        std::process::exit(run_agent(&scenario));
    }

    let filter = std::env::args().skip(1).find(|a| !a.starts_with('-'));
    let tests: Vec<(&str, fn())> = vec![
        (
            "shell_t01_t02_t05_immediate_query_no_newline_reply_and_reports",
            test_shell_t01_t02_t05,
        ),
        ("shell_t03_fragmented_frames", test_shell_t03_fragmented),
        ("shell_t04_coalesced_buffer", test_shell_t04_coalesced),
        (
            "shell_t06_silent_terminal_and_t07_plain_program",
            test_shell_t06_t07,
        ),
        (
            "shell_t08_concurrent_sessions_stay_isolated",
            test_shell_t08_concurrent,
        ),
        (
            "shell_t09_unknown_fields_and_t10_reconnect_isolation",
            test_shell_t09_t10,
        ),
        (
            "ssh_t12_pty_negotiation_fragmentation_and_concurrent_t08",
            test_ssh_t12,
        ),
        (
            "exec_task21_sigint_during_spawn_wait_and_spawn_err",
            test_task21_spawn_interrupt_and_err,
        ),
        (
            "exec_task21_sigterm_and_sighup_restore_termios",
            test_task21_signals_restore_termios,
        ),
        (
            "cli_task22_logs_escape_on_tty_and_raw_when_piped",
            test_task22_logs_escaping,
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
    eprintln!("osc7501_transport: {passed} passed, 0 failed");
}

// ---------------------------------------------------------------------------
// Synthetic OSC 7501 agent helper (runs under the sandboxed shell/SSH PTY)
// ---------------------------------------------------------------------------

fn enable_raw_fd(fd: libc::c_int) -> io::Result<libc::termios> {
    // SAFETY: `termios` is POD and zero-initialized before `tcgetattr`.
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open and `&mut orig` points to initialized stack memory.
    if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut raw = orig;
    // SAFETY: `raw` is a valid initialized `termios`.
    unsafe { libc::cfmakeraw(&mut raw) };
    // SAFETY: applying raw mode to open PTY slave fd 0.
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

fn run_agent(scenario: &str) -> i32 {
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
        "t07_plain" => {
            stdout.write_all(b"plain output line\n").unwrap();
            stdout.flush().unwrap();
            0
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
            // Confirm no leftover reply bytes sit on stdin before querying.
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
        "wait_sigterm" => {
            // Restore default dispositions in case the outer test runner started with SIGHUP ignored.
            // SAFETY: resetting `SIGHUP`/`SIGTERM` to `SIG_DFL` is async-signal-safe.
            unsafe {
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
            }
            let marker = PathBuf::from(std::env::var(DATA_ENV).unwrap()).join("ready");
            stdout.write_all(b"READY\n").unwrap();
            stdout.flush().unwrap();
            fs::write(marker, b"ready").unwrap();
            // Sleep quietly until terminated by forwarded signal.
            loop {
                thread::sleep(Duration::from_secs(10));
            }
        }
        other => panic!("unknown OSC 7501 scenario: {other}"),
    };
    // SAFETY: `orig` is the saved termios for open `STDIN_FILENO`.
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig) };
    code
}

// ---------------------------------------------------------------------------
// Test harness for driving `devcroft shell` with a real terminal PTY
// ---------------------------------------------------------------------------

struct SandboxHarness {
    root: PathBuf,
    home: PathBuf,
    sandbox_name: String,
    log_path: PathBuf,
    _keeper: thread::JoinHandle<()>,
}

impl SandboxHarness {
    fn start(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root = Path::new("/tmp").join(format!("dc-osc-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let sandbox_name = format!("osc-{id}");
        let state_dir = home.join(".local/share/devcroft").join(&sandbox_name);
        fs::create_dir_all(&state_dir).unwrap();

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
            sandbox_name,
            log_path,
            _keeper,
        }
    }

    fn write_shell_wrapper(&self, scenario: &str, data_dir: Option<&Path>) -> PathBuf {
        let script = self.root.join(format!("shell-{scenario}.sh"));
        let me = std::env::current_exe().unwrap();
        let data_export = match data_dir {
            Some(p) => format!("{DATA_ENV}='{}' ", p.display()),
            None => String::new(),
        };
        let body = format!(
            "#!/bin/sh\n{data_export}{SCENARIO_ENV}='{scenario}' exec '{}'\n",
            me.display()
        );
        fs::write(&script, body).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    fn spawn_shell(&self, pty_slave: libc::c_int, shell_bin: &Path) -> Child {
        use std::os::unix::process::CommandExt;
        let dup_stdio = || -> Stdio {
            // SAFETY: `pty_slave` is an open PTY slave descriptor for this test.
            let fd = unsafe { libc::dup(pty_slave) };
            assert!(fd >= 0, "dup(pty_slave) failed");
            // SAFETY: `fd` is a freshly duplicated owned descriptor.
            Stdio::from(unsafe { File::from_raw_fd(fd) })
        };
        let mut cmd = Command::new(DEVCROFT_BIN);
        cmd.args(["shell", "--no-up", &self.sandbox_name])
            .current_dir(&self.root)
            .env("HOME", &self.home)
            .env("SHELL", shell_bin)
            .stdin(dup_stdio())
            .stdout(dup_stdio())
            .stderr(dup_stdio());
        // Non-interactive test runners can inherit `SIGHUP = SIG_IGN`; reset to `SIG_DFL`
        // so `devcroft shell` tests exercise interactive terminal signal handling.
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

impl Drop for SandboxHarness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct TerminalDriver {
    master: File,
    slave_fd: libc::c_int,
    buffered: Vec<u8>,
}

impl TerminalDriver {
    fn new() -> Self {
        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let ws = libc::winsize {
            ws_row: 24,
            ws_col: 80,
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
                // Do one brief drain pass after child exit so buffered bytes flush.
                thread::sleep(Duration::from_millis(30));
                continue;
            }
            if exit_code.is_some() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "child did not exit in time; buffered={:?}",
                self.buffered
            );
        }
        (exit_code.unwrap(), std::mem::take(&mut self.buffered))
    }

    fn termios(&self) -> libc::termios {
        // SAFETY: zeroed `termios` filled by `tcgetattr` on open `slave_fd`.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `slave_fd` is valid until `Drop`.
        assert_eq!(unsafe { libc::tcgetattr(self.slave_fd, &mut t) }, 0);
        t
    }
}

impl Drop for TerminalDriver {
    fn drop(&mut self) {
        // SAFETY: `slave_fd` was opened by `open_pty` and is closed once here.
        unsafe { libc::close(self.slave_fd) };
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---------------------------------------------------------------------------
// Shell PTY tests: T01–T10
// ---------------------------------------------------------------------------

fn test_shell_t01_t02_t05() {
    let sb = SandboxHarness::start("t01");
    let script = sb.write_shell_wrapper("t01_t02_t05", None);
    let mut term = TerminalDriver::new();
    let mut child = sb.spawn_shell(term.slave_fd, &script);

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
        "shell PTY bytes must never go to paths.log"
    );
}

fn test_shell_t03_fragmented() {
    let sb = SandboxHarness::start("t03");
    let script = sb.write_shell_wrapper("t03_frag", None);
    let mut term = TerminalDriver::new();
    let mut child = sb.spawn_shell(term.slave_fd, &script);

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

fn test_shell_t04_coalesced() {
    let sb = SandboxHarness::start("t04");
    let script = sb.write_shell_wrapper("t04_coalesced", None);
    let mut term = TerminalDriver::new();
    let mut child = sb.spawn_shell(term.slave_fd, &script);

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

fn test_shell_t06_t07() {
    let sb = SandboxHarness::start("t06");
    let script_silent = sb.write_shell_wrapper("t06_silent", None);
    let mut term = TerminalDriver::new();
    let mut child = sb.spawn_shell(term.slave_fd, &script_silent);
    let q = term.read_until(QUERY_ST, Duration::from_secs(5));
    assert_eq!(q, QUERY_ST);
    // Do not reply at all (`T06`).
    let (code, rest) = term.drain_until_child_exits(&mut child, Duration::from_secs(5));
    assert_eq!(code, 0);
    assert_eq!(rest, b"SILENT_OK\n");

    let script_plain = sb.write_shell_wrapper("t07_plain", None);
    let mut term2 = TerminalDriver::new();
    let mut child2 = sb.spawn_shell(term2.slave_fd, &script_plain);
    let (code2, out2) = term2.drain_until_child_exits(&mut child2, Duration::from_secs(5));
    assert_eq!(code2, 0);
    assert_eq!(out2, b"plain output line\n");
    assert!(!out2.windows(5).any(|w| w == b"7501;"));
}

fn test_shell_t08_concurrent() {
    let sb = SandboxHarness::start("t08");
    let script_a = sb.write_shell_wrapper("t08_alpha", None);
    let script_b = sb.write_shell_wrapper("t08_beta", None);
    let mut term_a = TerminalDriver::new();
    let mut term_b = TerminalDriver::new();
    let mut child_a = sb.spawn_shell(term_a.slave_fd, &script_a);
    let mut child_b = sb.spawn_shell(term_b.slave_fd, &script_b);

    assert_eq!(
        term_a.read_until(b"\x1b]7501;?;tag=alpha\x1b\\", Duration::from_secs(5)),
        b"\x1b]7501;?;tag=alpha\x1b\\"
    );
    assert_eq!(
        term_b.read_until(b"\x1b]7501;?;tag=beta\x1b\\", Duration::from_secs(5)),
        b"\x1b]7501;?;tag=beta\x1b\\"
    );

    // Reply in reverse order to prove no shared queue mixup.
    term_b.write_all(b"\x1b]7501;?:tag=beta\x1b\\");
    term_a.write_all(b"\x1b]7501;?:tag=alpha\x1b\\");

    let (code_a, out_a) = term_a.drain_until_child_exits(&mut child_a, Duration::from_secs(5));
    let (code_b, out_b) = term_b.drain_until_child_exits(&mut child_b, Duration::from_secs(5));
    assert_eq!(code_a, 0);
    assert_eq!(code_b, 0);
    assert_eq!(out_a, b"\x1b]7501;state=working:app=alpha\x1b\\");
    assert_eq!(out_b, b"\x1b]7501;state=working:app=beta\x1b\\");
}

fn test_shell_t09_t10() {
    let sb = SandboxHarness::start("t09-t10");
    let s_unknown = sb.write_shell_wrapper("t09_unknown", None);
    let mut term = TerminalDriver::new();
    let mut child = sb.spawn_shell(term.slave_fd, &s_unknown);
    let (code, out) = term.drain_until_child_exits(&mut child, Duration::from_secs(5));
    assert_eq!(code, 0);
    assert_eq!(out, REPORT_UNKNOWN);

    let s1 = sb.write_shell_wrapper("t10_first", None);
    let mut term1 = TerminalDriver::new();
    let mut c1 = sb.spawn_shell(term1.slave_fd, &s1);
    assert_eq!(term1.read_until(QUERY_ST, Duration::from_secs(5)), QUERY_ST);
    term1.write_all(REPLY_ST);
    let (code1, out1) = term1.drain_until_child_exits(&mut c1, Duration::from_secs(5));
    assert_eq!(code1, 0);
    assert_eq!(out1, b"\x1b]7501;state=done:id=first\x1b\\");

    let s2 = sb.write_shell_wrapper("t10_second", None);
    let mut term2 = TerminalDriver::new();
    let mut c2 = sb.spawn_shell(term2.slave_fd, &s2);
    assert_eq!(
        term2.read_until(QUERY_BEL, Duration::from_secs(5)),
        QUERY_BEL
    );
    term2.write_all(REPLY_BEL);
    let (code2, out2) = term2.drain_until_child_exits(&mut c2, Duration::from_secs(5));
    assert_eq!(code2, 0);
    assert_eq!(out2, b"\x1b]7501;state=idle:id=second\x07");
}

// ---------------------------------------------------------------------------
// SSH PTY tests: T12 (`T01`–`T05`, fragmented packets, concurrent `T08`)
// ---------------------------------------------------------------------------

struct AcceptAnyServerKey;
impl client::Handler for AcceptAnyServerKey {
    type Error = russh::Error;
    async fn check_server_key(&mut self, _: &PublicKey) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

fn test_ssh_t12() {
    let sb = SandboxHarness::start("ssh");
    let sock = sb.root.join("ssh.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let client_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    ssh::start(
        listener,
        Arc::new(LocalSessionBackend),
        host_key.to_openssh(LineEnding::LF).unwrap().to_string(),
        client_key.public_key().to_openssh().unwrap(),
    );

    let frag_script = sb.write_shell_wrapper("t03_frag", None);
    let alpha_script = sb.write_shell_wrapper("t08_alpha", None);
    let beta_script = sb.write_shell_wrapper("t08_beta", None);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let mut handle = client::connect_stream(
            Arc::new(client::Config::default()),
            stream,
            AcceptAnyServerKey,
        )
        .await
        .unwrap();
        assert!(
            handle
                .authenticate_publickey(
                    "devcroft",
                    PrivateKeyWithHashAlg::new(Arc::new(client_key.clone()), None),
                )
                .await
                .unwrap()
                .success()
        );

        // 1. Fragmented query/reply/reports over a single SSH PTY channel (`T01`–`T05`).
        let mut ch = handle.channel_open_session().await.unwrap();
        ch.request_pty(false, "xterm-256color", 80, 24, 0, 0, &[])
            .await
            .unwrap();
        ch.exec(true, frag_script.to_str().unwrap()).await.unwrap();

        let mut received = Vec::new();
        while !received.ends_with(QUERY_ST) {
            match ch.wait().await.expect("query chunk") {
                ChannelMsg::Data { data } => received.extend_from_slice(&data),
                ChannelMsg::ExitStatus { .. } | ChannelMsg::Eof => panic!("early exit"),
                _ => {}
            }
        }
        assert_eq!(received, QUERY_ST);
        received.clear();

        // Send reply split across 3 separate SSH ChannelData packets, with no newline.
        for part in REPLY_ST.chunks(REPLY_ST.len().div_ceil(3)) {
            ch.data(part).await.unwrap();
            tokio::time::sleep(Duration::from_millis(4)).await;
        }

        let mut exit_code = None;
        while let Some(msg) = ch.wait().await {
            match msg {
                ChannelMsg::Data { data } => received.extend_from_slice(&data),
                ChannelMsg::ExitStatus { exit_status } => exit_code = Some(exit_status),
                ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => {}
            }
        }
        assert_eq!(exit_code, Some(0));
        let mut expected = Vec::new();
        expected.extend_from_slice(REPORT_WORKING);
        expected.extend_from_slice(REPORT_BLOCKED);
        assert_eq!(received, expected);

        // 2. Concurrent SSH PTY channels (`T08` over SSH).
        let mut ch_a = handle.channel_open_session().await.unwrap();
        ch_a.request_pty(false, "xterm-256color", 80, 24, 0, 0, &[])
            .await
            .unwrap();
        ch_a.exec(true, alpha_script.to_str().unwrap())
            .await
            .unwrap();

        let mut ch_b = handle.channel_open_session().await.unwrap();
        ch_b.request_pty(false, "xterm-256color", 80, 24, 0, 0, &[])
            .await
            .unwrap();
        ch_b.exec(true, beta_script.to_str().unwrap())
            .await
            .unwrap();

        async fn wait_for(ch: &mut russh::Channel<client::Msg>, needle: &[u8]) -> Vec<u8> {
            let mut buf = Vec::new();
            while !buf.ends_with(needle) {
                match ch.wait().await.expect("ssh data") {
                    ChannelMsg::Data { data } => buf.extend_from_slice(&data),
                    ChannelMsg::Success | ChannelMsg::WindowAdjusted { .. } => {}
                    other => panic!("unexpected ssh msg before {needle:?}: {other:?}"),
                }
            }
            buf
        }
        assert_eq!(
            wait_for(&mut ch_a, b"\x1b]7501;?;tag=alpha\x1b\\").await,
            b"\x1b]7501;?;tag=alpha\x1b\\"
        );
        assert_eq!(
            wait_for(&mut ch_b, b"\x1b]7501;?;tag=beta\x1b\\").await,
            b"\x1b]7501;?;tag=beta\x1b\\"
        );

        ch_b.data(b"\x1b]7501;?:tag=beta\x1b\\" as &[u8])
            .await
            .unwrap();
        ch_a.data(b"\x1b]7501;?:tag=alpha\x1b\\" as &[u8])
            .await
            .unwrap();

        async fn finish(ch: &mut russh::Channel<client::Msg>) -> (Option<u32>, Vec<u8>) {
            let mut buf = Vec::new();
            let mut status = None;
            while let Some(msg) = ch.wait().await {
                match msg {
                    ChannelMsg::Data { data } => buf.extend_from_slice(&data),
                    ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                    ChannelMsg::Eof | ChannelMsg::Close => break,
                    _ => {}
                }
            }
            (status, buf)
        }
        let (st_a, out_a) = finish(&mut ch_a).await;
        let (st_b, out_b) = finish(&mut ch_b).await;
        assert_eq!(st_a, Some(0));
        assert_eq!(st_b, Some(0));
        assert_eq!(out_a, b"\x1b]7501;state=working:app=alpha\x1b\\");
        assert_eq!(out_b, b"\x1b]7501;state=working:app=beta\x1b\\");
    });
}

// ---------------------------------------------------------------------------
// Task 2.1: Terminal mode safety (`SIGINT` during spawn, `SpawnErr`, `SIGTERM`, `SIGHUP`)
// ---------------------------------------------------------------------------

fn test_task21_spawn_interrupt_and_err() {
    // 1. Stalling keeper never sends SpawnOk: Ctrl-C / SIGINT terminates client cleanly,
    // and local PTY attributes stay canonical + echo unchanged.
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let root = Path::new("/tmp").join(format!("dc-osc-stall-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let home = root.join("home");
    let sandbox_name = format!("stall-{id}");
    let state_dir = home.join(".local/share/devcroft").join(&sandbox_name);
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(
        state_dir.join("keeper.pid"),
        format!("{} 0", std::process::id()),
    )
    .unwrap();
    let listener = UnixListener::bind(state_dir.join("control.sock")).unwrap();
    let _stall_keeper = thread::spawn(move || {
        let mut held = Vec::new();
        // Hold accepted Spawn connection open without replying (`SpawnOk`), ignoring probe.
        while let Ok((stream, _)) = listener.accept() {
            held.push(stream);
        }
    });

    let term = TerminalDriver::new();
    let before = term.termios();
    let dup = |fd| {
        // SAFETY: `fd` is open PTY slave descriptor.
        let n = unsafe { libc::dup(fd) };
        // SAFETY: `n` is a newly duped owned descriptor.
        Stdio::from(unsafe { File::from_raw_fd(n) })
    };
    let mut child = Command::new(DEVCROFT_BIN)
        .args(["shell", "--no-up", &sandbox_name])
        .current_dir(&root)
        .env("HOME", &home)
        .env("SHELL", "/definitely/missing/shell")
        .stdin(dup(term.slave_fd))
        .stdout(dup(term.slave_fd))
        .stderr(dup(term.slave_fd))
        .spawn()
        .unwrap();

    thread::sleep(Duration::from_millis(150));
    // SAFETY: `child.id()` is a running child owned by this test.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
    let status = child.wait().unwrap();
    assert!(
        !status.success(),
        "SIGINT during spawn wait should terminate client"
    );
    let after = term.termios();
    assert_eq!(
        after.c_lflag & !libc::PENDIN,
        before.c_lflag & !libc::PENDIN
    );
    assert_ne!(after.c_lflag & (libc::ICANON | libc::ECHO), 0);
    let _ = fs::remove_dir_all(&root);

    // 2. Keeper refuses Spawn (`SpawnErr`): error prints in cooked mode, termios stays original.
    let id2 = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let root2 = Path::new("/tmp").join(format!("dc-osc-err-{}-{id2}", std::process::id()));
    let _ = fs::remove_dir_all(&root2);
    let home2 = root2.join("home");
    let sandbox_err = format!("err-{id2}");
    let state_err = home2.join(".local/share/devcroft").join(&sandbox_err);
    fs::create_dir_all(&state_err).unwrap();
    fs::write(
        state_err.join("keeper.pid"),
        format!("{} 0", std::process::id()),
    )
    .unwrap();
    let err_listener = UnixListener::bind(state_err.join("control.sock")).unwrap();
    let _err_keeper = thread::spawn(move || {
        use devcroft::keeper::protocol::{Frame, read_frame, write_frame};
        while let Ok((mut stream, _)) = err_listener.accept() {
            if let Ok(Frame::Spawn(_)) = read_frame(&mut stream) {
                let _ = write_frame(
                    &mut stream,
                    &Frame::SpawnErr {
                        message: "synthetic spawn refusal".to_string(),
                    },
                );
            }
        }
    });

    let mut term_err = TerminalDriver::new();
    let before_err = term_err.termios();
    let mut c_err = Command::new(DEVCROFT_BIN)
        .args(["shell", "--no-up", &sandbox_err])
        .current_dir(&root2)
        .env("HOME", &home2)
        .env("SHELL", "/nonexistent/devcroft-osc7501-missing-shell")
        .stdin(dup(term_err.slave_fd))
        .stdout(dup(term_err.slave_fd))
        .stderr(dup(term_err.slave_fd))
        .spawn()
        .unwrap();
    let (code, out) = term_err.drain_until_child_exits(&mut c_err, Duration::from_secs(5));
    assert_eq!(code, 5);
    let out_str = String::from_utf8_lossy(&out);
    assert!(
        out_str.contains("keeper refused to spawn: synthetic spawn refusal"),
        "{out_str}"
    );
    assert_eq!(
        term_err.termios().c_lflag & !libc::PENDIN,
        before_err.c_lflag & !libc::PENDIN
    );
    let _ = fs::remove_dir_all(&root2);
}

fn test_task21_signals_restore_termios() {
    for sig in [libc::SIGTERM, libc::SIGHUP] {
        let sb = SandboxHarness::start("sig-restore");
        let ready_dir = sb.root.join("ready");
        fs::create_dir_all(&ready_dir).unwrap();
        let script = sb.write_shell_wrapper("wait_sigterm", Some(&ready_dir));
        let mut term = TerminalDriver::new();
        let before = term.termios();
        assert_ne!(before.c_lflag & (libc::ICANON | libc::ECHO), 0);

        let mut child = sb.spawn_shell(term.slave_fd, &script);
        let ready_banner = term.read_until(b"READY\n", Duration::from_secs(5));
        assert_eq!(ready_banner, b"READY\n");

        let during = term.termios();
        assert_eq!(
            during.c_lflag & (libc::ICANON | libc::ECHO),
            0,
            "client should be in raw mode once session started"
        );

        // SAFETY: `child.id()` is a live child running `devcroft shell`.
        unsafe { libc::kill(child.id() as libc::pid_t, sig) };
        let (code, _) = term.drain_until_child_exits(&mut child, Duration::from_secs(8));
        assert_ne!(code, 0);

        let after = term.termios();
        assert_eq!(
            after.c_lflag & !libc::PENDIN,
            before.c_lflag & !libc::PENDIN,
            "signal {sig} must restore original terminal settings"
        );
        assert_ne!(after.c_lflag & (libc::ICANON | libc::ECHO), 0);
    }
}

// ---------------------------------------------------------------------------
// Task 2.2: `devcroft logs` escapes on TTY and stays byte-identical on pipe
// ---------------------------------------------------------------------------

fn test_task22_logs_escaping() {
    let sb = SandboxHarness::start("logs");
    let raw_log = b"2026-12-08T00:00:00Z spawn session=1\n\
        hook: \x1b]7501;state=working:app=evil\x1b\\\n\
        bel: \x1b]7501;state=blocked\x07\n\
        c1raw: \x9d7501;state=done\x9c\n\
        c1utf8: \xc2\x9d7501;state=error\n\
        tab\tkept\n";
    fs::write(&sb.log_path, raw_log).unwrap();

    // 1. Piped output matches the log file bytes verbatim.
    let piped = Command::new(DEVCROFT_BIN)
        .args(["logs", &sb.sandbox_name])
        .current_dir(&sb.root)
        .env("HOME", &sb.home)
        .output()
        .unwrap();
    assert!(piped.status.success(), "{piped:?}");
    assert_eq!(piped.stdout, raw_log);

    // 2. TTY output escapes every C0 (except \n/\t) and C1 control character.
    let mut term = TerminalDriver::new();
    let dup = |fd| {
        // SAFETY: `fd` is open PTY slave descriptor.
        let n = unsafe { libc::dup(fd) };
        // SAFETY: `n` is a newly duped owned descriptor.
        Stdio::from(unsafe { File::from_raw_fd(n) })
    };
    let mut child = Command::new(DEVCROFT_BIN)
        .args(["logs", &sb.sandbox_name])
        .current_dir(&sb.root)
        .env("HOME", &sb.home)
        .stdin(Stdio::null())
        .stdout(dup(term.slave_fd))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (code, tty_out) = term.drain_until_child_exits(&mut child, Duration::from_secs(5));
    assert_eq!(code, 0);
    assert!(
        !tty_out.contains(&0x1b),
        "TTY logs must not emit raw ESC: {tty_out:?}"
    );
    assert!(
        !tty_out.contains(&0x07),
        "TTY logs must not emit raw BEL: {tty_out:?}"
    );
    assert!(
        !tty_out.contains(&0x9d),
        "TTY logs must not emit raw C1 0x9d: {tty_out:?}"
    );
    let tty_str = String::from_utf8_lossy(&tty_out);
    assert!(
        tty_str.contains("\\x1b]7501;state=working:app=evil\\x1b\\"),
        "{tty_str}"
    );
    assert!(tty_str.contains("\\x9d7501;state=done"), "{tty_str}");
    assert!(tty_str.contains("\\x9d7501;state=error"), "{tty_str}");
    assert!(tty_str.contains("tab\tkept"), "{tty_str}");
}
