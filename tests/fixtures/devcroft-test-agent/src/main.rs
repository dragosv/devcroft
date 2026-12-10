use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Personality {
    CliPty,
    Osc7501,
    ProcTree,
    Sentinel,
    CredEcho,
    #[cfg(target_os = "macos")]
    Procargs,
}

impl Personality {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "cli-pty" | "cli" | "pty" => Some(Self::CliPty),
            "osc7501" => Some(Self::Osc7501),
            "proc-tree" => Some(Self::ProcTree),
            "sentinel" => Some(Self::Sentinel),
            "cred-echo" => Some(Self::CredEcho),
            #[cfg(target_os = "macos")]
            "procargs" => Some(Self::Procargs),
            _ => None,
        }
    }
}

fn dispatch_personality(
    argv0: &str,
    args: &[String],
) -> Result<(Personality, Vec<String>), String> {
    let base = Path::new(argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(argv0);
    if let Some(p) = Personality::from_name(base) {
        return Ok((p, args.to_vec()));
    }
    let Some(first) = args.first() else {
        return Err(
            "usage: devcroft-test-agent <cli-pty|osc7501|proc-tree|sentinel|cred-echo> [args...]"
                .to_owned(),
        );
    };
    let Some(p) = Personality::from_name(first) else {
        return Err(format!("unknown personality: {first}"));
    };
    Ok((p, args[1..].to_vec()))
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = env::args().collect();
    let argv0 = raw_args
        .first()
        .map(String::as_str)
        .unwrap_or("devcroft-test-agent");
    let rest = if raw_args.len() > 1 {
        &raw_args[1..]
    } else {
        &[]
    };
    let (personality, args) = match dispatch_personality(argv0, rest) {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    let code = match personality {
        Personality::CliPty => run_cli_pty(&raw_args, &args),
        Personality::Osc7501 => run_osc7501(&args),
        Personality::ProcTree => run_proc_tree(&args),
        Personality::Sentinel => run_sentinel(&raw_args, &args),
        Personality::CredEcho => run_cred_echo(&args),
        #[cfg(target_os = "macos")]
        Personality::Procargs => run_procargs(&args),
    };
    ExitCode::from(code)
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn is_tty(fd: RawFd) -> bool {
    // SAFETY: `isatty` safely queries any integer fd and returns 0/1 without dereferencing memory.
    unsafe { libc::isatty(fd) != 0 }
}

fn winsize(fd: RawFd) -> Option<(u16, u16)> {
    let mut ws = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `ws` is a valid initialized `libc::winsize` buffer passed to `TIOCGWINSZ`.
    let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
    if rc == 0 {
        Some((ws.ws_row, ws.ws_col))
    } else {
        None
    }
}

fn run_cli_pty(raw_argv: &[String], args: &[String]) -> u8 {
    let mut json = false;
    let mut echo = false;
    let mut write_file: Option<(PathBuf, String)> = None;
    let mut run_cmd: Option<Vec<String>> = None;
    let mut exit_code: u8 = 0;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--echo" => echo = true,
            "--write-file" => {
                if i + 2 >= args.len() {
                    eprintln!("--write-file requires <path> <content>");
                    return 2;
                }
                write_file = Some((PathBuf::from(&args[i + 1]), args[i + 2].clone()));
                i += 2;
            }
            "--run-cmd" => {
                if i + 1 >= args.len() {
                    eprintln!("--run-cmd requires <prog> [args...]");
                    return 2;
                }
                run_cmd = Some(args[i + 1..].to_vec());
                break;
            }
            "--exit" => {
                if i + 1 >= args.len() {
                    eprintln!("--exit requires <code>");
                    return 2;
                }
                match args[i + 1].parse::<u8>() {
                    Ok(c) => exit_code = c,
                    Err(_) => {
                        eprintln!("invalid --exit code: {}", args[i + 1]);
                        return 2;
                    }
                }
                i += 1;
            }
            other => {
                eprintln!("cli-pty: unknown flag: {other}");
                return 2;
            }
        }
        i += 1;
    }

    let cwd = env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let stdin_tty = is_tty(libc::STDIN_FILENO);
    let stdout_tty = is_tty(libc::STDOUT_FILENO);
    let stderr_tty = is_tty(libc::STDERR_FILENO);
    let size = winsize(libc::STDOUT_FILENO).or_else(|| winsize(libc::STDIN_FILENO));
    let term = env::var("TERM").unwrap_or_default();
    let path_env = env::var("PATH").unwrap_or_default();
    let home = env::var("HOME").unwrap_or_default();
    let shell = env::var("SHELL").unwrap_or_default();

    if json {
        let argv_json: Vec<String> = raw_argv.iter().map(|s| json_escape(s)).collect();
        let (rows, cols) = size
            .map(|(r, c)| (r.to_string(), c.to_string()))
            .unwrap_or(("null".into(), "null".into()));
        println!(
            "{{\"argv\":[{}],\"cwd\":{},\"isatty_stdin\":{},\"isatty_stdout\":{},\"isatty_stderr\":{},\"rows\":{},\"cols\":{},\"TERM\":{},\"PATH\":{},\"HOME\":{},\"SHELL\":{}}}",
            argv_json.join(","),
            json_escape(&cwd),
            stdin_tty,
            stdout_tty,
            stderr_tty,
            rows,
            cols,
            json_escape(&term),
            json_escape(&path_env),
            json_escape(&home),
            json_escape(&shell),
        );
    } else {
        println!("argv={raw_argv:?}");
        println!("cwd={cwd}");
        println!("isatty_stdin={stdin_tty}");
        println!("isatty_stdout={stdout_tty}");
        println!("isatty_stderr={stderr_tty}");
        match size {
            Some((r, c)) => {
                println!("rows={r}");
                println!("cols={c}");
            }
            None => {
                println!("rows=none");
                println!("cols=none");
            }
        }
        println!("TERM={term}");
        println!("PATH={path_env}");
        println!("HOME={home}");
        println!("SHELL={shell}");
    }

    if let Some((path, content)) = write_file {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        if let Err(e) = fs::write(&path, content.as_bytes()) {
            eprintln!("cli-pty write-file {}: {e}", path.display());
            return 1;
        }
    }

    if let Some(cmd_args) = run_cmd {
        let status = Command::new(&cmd_args[0]).args(&cmd_args[1..]).status();
        match status {
            Ok(s) => {
                if !s.success() {
                    return s.code().unwrap_or(1) as u8;
                }
            }
            Err(e) => {
                eprintln!("cli-pty run-cmd {}: {e}", cmd_args[0]);
                return 1;
            }
        }
    }

    if echo {
        let mut buf = Vec::new();
        if let Err(e) = io::stdin().read_to_end(&mut buf) {
            eprintln!("cli-pty echo read: {e}");
            return 1;
        }
        if let Err(e) = io::stdout().write_all(&buf) {
            eprintln!("cli-pty echo write: {e}");
            return 1;
        }
        let _ = io::stdout().flush();
    }

    exit_code
}

struct TermiosGuard {
    fd: RawFd,
    original: libc::termios,
}

impl TermiosGuard {
    fn enter_raw(fd: RawFd) -> io::Result<Option<Self>> {
        if !is_tty(fd) {
            return Ok(None);
        }
        // SAFETY: zeroed termios struct overwritten immediately by `tcgetattr`.
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: `original` is a valid aligned `termios` buffer on a live TTY fd.
            let rc = unsafe { libc::tcgetattr(fd, &mut original) };
            if rc == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
        let mut raw = original;
        // SAFETY: `raw` is a valid initialized `termios` struct.
        unsafe { libc::cfmakeraw(&mut raw) };
        raw.c_cc[libc::VMIN] = 0;
        raw.c_cc[libc::VTIME] = 0;
        loop {
            // SAFETY: `raw` is a valid initialized `termios` struct for `fd`.
            let rc = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) };
            if rc == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
        Ok(Some(Self { fd, original }))
    }
}

impl Drop for TermiosGuard {
    fn drop(&mut self) {
        loop {
            // SAFETY: restores saved `original` termios on `self.fd`.
            let rc = unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.original) };
            if rc == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }
}

fn find_osc_terminator(buf: &[u8]) -> Option<usize> {
    if let Some(pos) = buf.windows(2).position(|w| w == b"\x1b\\") {
        return Some(pos + 2);
    }
    buf.iter().position(|&b| b == 0x07).map(|pos| pos + 1)
}

fn format_hex_and_escaped(bytes: &[u8]) -> (String, String) {
    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut escaped = String::new();
    for &b in bytes {
        match b {
            0x1b => escaped.push_str("\\x1b"),
            0x07 => escaped.push_str("\\x07"),
            b'\n' => escaped.push_str("\\n"),
            b'\r' => escaped.push_str("\\r"),
            b'\\' => escaped.push_str("\\\\"),
            0x20..=0x7e => escaped.push(b as char),
            _ => escaped.push_str(&format!("\\x{b:02x}")),
        }
    }
    (hex.join(" "), escaped)
}

fn run_osc7501(args: &[String]) -> u8 {
    let mut bel = false;
    let mut timeout_ms: u64 = 2000;
    let mut emit_payloads: Vec<String> = Vec::new();
    let mut report_path: Option<PathBuf> = None;
    let mut no_query = false;
    let mut expect_reply = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bel" => bel = true,
            "--no-query" => no_query = true,
            "--expect-reply" => expect_reply = true,
            "--timeout-ms" => {
                if i + 1 >= args.len() {
                    eprintln!("--timeout-ms requires <ms>");
                    return 2;
                }
                match args[i + 1].parse::<u64>() {
                    Ok(ms) => timeout_ms = ms,
                    Err(_) => {
                        eprintln!("invalid --timeout-ms: {}", args[i + 1]);
                        return 2;
                    }
                }
                i += 1;
            }
            "--emit" => {
                if i + 1 >= args.len() {
                    eprintln!("--emit requires <payload>");
                    return 2;
                }
                emit_payloads.push(args[i + 1].clone());
                i += 1;
            }
            "--report" => {
                if i + 1 >= args.len() {
                    eprintln!("--report requires <path>");
                    return 2;
                }
                report_path = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            other => {
                eprintln!("osc7501: unknown flag: {other}");
                return 2;
            }
        }
        i += 1;
    }

    let _guard = match TermiosGuard::enter_raw(libc::STDIN_FILENO) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("osc7501 raw mode: {e}");
            return 1;
        }
    };

    let term = if bel { "\x07" } else { "\x1b\\" };
    let mut stdout = io::stdout();

    for payload in &emit_payloads {
        let seq = format!("\x1b]7501;{payload}{term}");
        if let Err(e) = stdout.write_all(seq.as_bytes()) {
            eprintln!("osc7501 write emit: {e}");
            return 1;
        }
    }

    let mut reply = Vec::new();
    let mut timed_out = false;
    if !no_query {
        let query = format!("\x1b]7501;?{term}");
        if let Err(e) = stdout
            .write_all(query.as_bytes())
            .and_then(|()| stdout.flush())
        {
            eprintln!("osc7501 write query: {e}");
            return 1;
        }

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if find_osc_terminator(&reply).is_some() {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                timed_out = true;
                break;
            }
            let poll_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: points to a valid single `pollfd` struct.
            let n = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                eprintln!("osc7501 poll: {err}");
                return 1;
            }
            if n == 0 {
                timed_out = true;
                break;
            }
            let mut chunk = [0u8; 256];
            // SAFETY: reads at most `chunk.len()` bytes from `STDIN_FILENO` into initialized stack memory.
            let got = unsafe {
                libc::read(
                    libc::STDIN_FILENO,
                    chunk.as_mut_ptr().cast::<libc::c_void>(),
                    chunk.len(),
                )
            };
            if got < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted
                    || err.kind() == io::ErrorKind::WouldBlock
                {
                    continue;
                }
                eprintln!("osc7501 read: {err}");
                return 1;
            }
            if got == 0 {
                timed_out = true;
                break;
            }
            reply.extend_from_slice(&chunk[..got as usize]);
        }
    } else {
        let _ = stdout.flush();
    }

    let (hex, escaped) = format_hex_and_escaped(&reply);
    let report = format!(
        "no_query={no_query}\ntimed_out={timed_out}\nbytes_len={}\nhex={hex}\nescaped={escaped}\n",
        reply.len()
    );
    if let Some(path) = report_path {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        if let Err(e) = fs::write(&path, report.as_bytes()) {
            eprintln!("osc7501 write report: {e}");
            return 1;
        }
    } else if !no_query {
        eprint!("{report}");
    }

    if !no_query && expect_reply && (timed_out || find_osc_terminator(&reply).is_none()) {
        return 1;
    }
    0
}

fn write_pidfile(pidfile: Option<&Path>, pid: libc::pid_t) {
    if let Some(path) = pidfile {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("tmp");
        let _ = fs::write(&tmp, format!("{pid}\n"));
        let _ = fs::rename(&tmp, path);
    }
}

fn sleep_ms_and_exit(sleep_ms: u64, marker: Option<&Path>) -> ! {
    std::thread::sleep(Duration::from_millis(sleep_ms));
    if let Some(path) = marker {
        let _ = fs::write(path, format!("pid={}\n", std::process::id()));
    }
    // SAFETY: terminating forked child cleanly without unwinding parent state.
    unsafe { libc::_exit(0) };
}

fn run_proc_tree(args: &[String]) -> u8 {
    let mut mode: Option<&str> = None;
    let mut pidfile: Option<PathBuf> = None;
    let mut marker: Option<PathBuf> = None;
    let mut sleep_ms: u64 = 60_000;
    let mut hold_ms: u64 = 2_000;
    let mut close_stdio = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--setsid" => mode = Some("setsid"),
            "--double-fork" => mode = Some("double-fork"),
            "--inherited-stdio" => mode = Some("inherited-stdio"),
            "--close-stdio" => close_stdio = true,
            "--pidfile" => {
                if i + 1 >= args.len() {
                    eprintln!("--pidfile requires <path>");
                    return 2;
                }
                pidfile = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--marker" => {
                if i + 1 >= args.len() {
                    eprintln!("--marker requires <path>");
                    return 2;
                }
                marker = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--sleep-ms" => {
                if i + 1 >= args.len() {
                    eprintln!("--sleep-ms requires <ms>");
                    return 2;
                }
                match args[i + 1].parse::<u64>() {
                    Ok(v) => sleep_ms = v,
                    Err(_) => {
                        eprintln!("invalid --sleep-ms: {}", args[i + 1]);
                        return 2;
                    }
                }
                i += 1;
            }
            "--hold-ms" => {
                if i + 1 >= args.len() {
                    eprintln!("--hold-ms requires <ms>");
                    return 2;
                }
                match args[i + 1].parse::<u64>() {
                    Ok(v) => hold_ms = v,
                    Err(_) => {
                        eprintln!("invalid --hold-ms: {}", args[i + 1]);
                        return 2;
                    }
                }
                i += 1;
            }
            other => {
                eprintln!("proc-tree: unknown flag: {other}");
                return 2;
            }
        }
        i += 1;
    }

    match mode {
        Some("setsid") => {
            // SAFETY: forks single-threaded fixture process; child only uses async-safe/isolated state and `_exit`.
            let pid = unsafe { libc::fork() };
            if pid < 0 {
                eprintln!("fork failed: {}", io::Error::last_os_error());
                return 1;
            }
            if pid == 0 {
                // SAFETY: resets signal handlers so `SIGTERM` kills the child reliably.
                unsafe {
                    libc::signal(libc::SIGTERM, libc::SIG_DFL);
                    libc::setsid();
                }
                if close_stdio {
                    // SAFETY: closing standard fds on demand inside child only.
                    unsafe {
                        libc::close(libc::STDIN_FILENO);
                        libc::close(libc::STDOUT_FILENO);
                        libc::close(libc::STDERR_FILENO);
                    }
                }
                let child_pid = std::process::id() as libc::pid_t;
                write_pidfile(pidfile.as_deref(), child_pid);
                sleep_ms_and_exit(sleep_ms, marker.as_deref());
            }
            println!("parent_pid={} child_pid={pid}", std::process::id());
            0
        }
        Some("double-fork") => {
            // SAFETY: first fork creates intermediate child that calls `setsid` and forks grandchild.
            let first = unsafe { libc::fork() };
            if first < 0 {
                eprintln!("first fork failed: {}", io::Error::last_os_error());
                return 1;
            }
            if first == 0 {
                // SAFETY: child creates new session before second fork.
                unsafe {
                    libc::signal(libc::SIGTERM, libc::SIG_DFL);
                    libc::setsid();
                }
                // SAFETY: second fork orphans grandchild to init/subreaper while intermediate exits.
                let grand = unsafe { libc::fork() };
                if grand < 0 {
                    // SAFETY: exit failed child immediately.
                    unsafe { libc::_exit(1) };
                }
                if grand > 0 {
                    // SAFETY: intermediate child exits immediately so grandchild is reparented.
                    unsafe { libc::_exit(0) };
                }
                if close_stdio {
                    // SAFETY: closing standard fds on demand inside grandchild only.
                    unsafe {
                        libc::close(libc::STDIN_FILENO);
                        libc::close(libc::STDOUT_FILENO);
                        libc::close(libc::STDERR_FILENO);
                    }
                }
                let grand_pid = std::process::id() as libc::pid_t;
                write_pidfile(pidfile.as_deref(), grand_pid);
                sleep_ms_and_exit(sleep_ms, marker.as_deref());
            }
            let mut status: libc::c_int = 0;
            // SAFETY: reaps intermediate `first` child so parent exits cleanly.
            unsafe { libc::waitpid(first, &mut status, 0) };
            println!("parent_pid={} intermediate_pid={first}", std::process::id());
            0
        }
        Some("inherited-stdio") => {
            // SAFETY: forks child holding inherited stdout/stderr for `hold_ms`.
            let pid = unsafe { libc::fork() };
            if pid < 0 {
                eprintln!("fork failed: {}", io::Error::last_os_error());
                return 1;
            }
            if pid == 0 {
                // SAFETY: resets signal handler to default.
                unsafe { libc::signal(libc::SIGTERM, libc::SIG_DFL) };
                let child_pid = std::process::id() as libc::pid_t;
                write_pidfile(pidfile.as_deref(), child_pid);
                sleep_ms_and_exit(hold_ms, marker.as_deref());
            }
            println!("parent_pid={} child_pid={pid}", std::process::id());
            let _ = io::stdout().flush();
            0
        }
        _ => {
            eprintln!("proc-tree requires one of --setsid, --double-fork, --inherited-stdio");
            2
        }
    }
}

fn run_sentinel(raw_argv: &[String], args: &[String]) -> u8 {
    let mut marker: Option<PathBuf> = env::var_os("DEVCROFT_SENTINEL_MARKER").map(PathBuf::from);
    let mut exit_code: u8 = 0;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--marker" => {
                if i + 1 >= args.len() {
                    eprintln!("--marker requires <path>");
                    return 2;
                }
                marker = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--exit" => {
                if i + 1 >= args.len() {
                    eprintln!("--exit requires <code>");
                    return 2;
                }
                match args[i + 1].parse::<u8>() {
                    Ok(c) => exit_code = c,
                    Err(_) => {
                        eprintln!("invalid --exit code: {}", args[i + 1]);
                        return 2;
                    }
                }
                i += 1;
            }
            other => {
                eprintln!("sentinel: unknown flag: {other}");
                return 2;
            }
        }
        i += 1;
    }

    let path = marker.unwrap_or_else(|| PathBuf::from("sentinel.marker"));
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let cwd = env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let line = format!("pid={} cwd={cwd} argv={raw_argv:?}\n", std::process::id());
    if let Err(e) = fs::write(&path, line.as_bytes()) {
        eprintln!("sentinel write {}: {e}", path.display());
        return 1;
    }
    exit_code
}

fn run_cred_echo(args: &[String]) -> u8 {
    let mut vars: Vec<String> = Vec::new();
    let mut prefixes: Vec<String> = Vec::new();
    let mut report_file: Option<PathBuf> = None;
    let mut report_unix: Option<PathBuf> = None;
    let mut http_post: Option<(String, String)> = None;
    let mut headers: Vec<(String, String)> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--var" => {
                if i + 1 >= args.len() {
                    eprintln!("--var requires <NAME>");
                    return 2;
                }
                vars.push(args[i + 1].clone());
                i += 1;
            }
            "--prefix" => {
                if i + 1 >= args.len() {
                    eprintln!("--prefix requires <P>");
                    return 2;
                }
                prefixes.push(args[i + 1].clone());
                i += 1;
            }
            "--report-file" => {
                if i + 1 >= args.len() {
                    eprintln!("--report-file requires <path>");
                    return 2;
                }
                report_file = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--report-unix" => {
                if i + 1 >= args.len() {
                    eprintln!("--report-unix requires <socket_path>");
                    return 2;
                }
                report_unix = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--http-post" => {
                if i + 2 >= args.len() {
                    eprintln!("--http-post requires <host:port> <path>");
                    return 2;
                }
                http_post = Some((args[i + 1].clone(), args[i + 2].clone()));
                i += 2;
            }
            "--header" => {
                if i + 1 >= args.len() {
                    eprintln!("--header requires <Name: Value>");
                    return 2;
                }
                let Some((k, v)) = args[i + 1].split_once(':') else {
                    eprintln!("--header must be Name: Value");
                    return 2;
                };
                headers.push((k.trim().to_owned(), v.trim().to_owned()));
                i += 1;
            }
            "--header-env" => {
                if i + 1 >= args.len() {
                    eprintln!("--header-env requires <Name>=<ENV_VAR>");
                    return 2;
                }
                let Some((name, env_var)) = args[i + 1].split_once('=') else {
                    eprintln!("--header-env must be Name=ENV_VAR");
                    return 2;
                };
                let val = env::var(env_var).unwrap_or_default();
                headers.push((name.trim().to_owned(), val));
                i += 1;
            }
            other => {
                eprintln!("cred-echo: unknown flag: {other}");
                return 2;
            }
        }
        i += 1;
    }

    if report_file.is_none() && report_unix.is_none() {
        eprintln!("cred-echo requires --report-file <path> or --report-unix <socket>");
        return 2;
    }

    let mut env_pairs: Vec<(String, String)> = env::vars()
        .filter(|(k, _)| {
            if vars.is_empty() && prefixes.is_empty() {
                true
            } else {
                vars.iter().any(|v| v == k) || prefixes.iter().any(|p| k.starts_with(p))
            }
        })
        .collect();
    env_pairs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut report = String::new();
    for (k, v) in &env_pairs {
        report.push_str(&format!("env:{k}={v}\n"));
    }

    if let Some((addr, path)) = http_post {
        let mut req = format!("POST {path} HTTP/1.1\r\nHost: {addr}\r\n");
        for (name, val) in &headers {
            req.push_str(&format!("{name}: {val}\r\n"));
        }
        let body = b"{}";
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        ));
        match TcpStream::connect(&addr) {
            Ok(mut stream) => {
                if stream.write_all(req.as_bytes()).is_ok() && stream.write_all(body).is_ok() {
                    let mut resp = Vec::new();
                    let _ = stream.read_to_end(&mut resp);
                    let first_line = String::from_utf8_lossy(&resp)
                        .lines()
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    report.push_str(&format!("http_status:{first_line}\n"));
                } else {
                    report.push_str("http_error:write_failed\n");
                }
            }
            Err(e) => {
                report.push_str(&format!("http_error:{e}\n"));
            }
        }
    }

    if let Some(path) = report_file {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        if let Err(e) = fs::write(&path, report.as_bytes()) {
            eprintln!("cred-echo report-file {}: {e}", path.display());
            return 1;
        }
    }
    if let Some(sock) = report_unix {
        match UnixStream::connect(&sock) {
            Ok(mut s) => {
                if let Err(e) = s.write_all(report.as_bytes()) {
                    eprintln!("cred-echo report-unix write: {e}");
                    return 1;
                }
            }
            Err(e) => {
                eprintln!("cred-echo report-unix connect {}: {e}", sock.display());
                return 1;
            }
        }
    }
    0
}

#[cfg(target_os = "macos")]
fn run_procargs(args: &[String]) -> u8 {
    let mut pid: Option<libc::pid_t> = None;
    let mut canary: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--canary" => {
                if i + 1 >= args.len() {
                    eprintln!("procargs: --canary requires <needle>");
                    return 2;
                }
                canary = Some(args[i + 1].clone());
                i += 1;
            }
            other if pid.is_none() => match other.parse::<libc::pid_t>() {
                Ok(v) if v > 0 => pid = Some(v),
                _ => {
                    eprintln!("procargs: invalid pid: {other}");
                    return 2;
                }
            },
            other => {
                eprintln!("procargs: unknown argument: {other}");
                return 2;
            }
        }
        i += 1;
    }

    let Some(target_pid) = pid else {
        eprintln!("usage: devcroft-test-agent procargs <pid> [--canary <needle>]");
        return 2;
    };

    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, target_pid];
    let mut size: libc::size_t = 0;
    // SAFETY: `mib` has 3 valid `c_int` entries; null `oldp` queries required buffer size into `size`.
    let rc_query = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc_query != 0 {
        let err = io::Error::last_os_error();
        let errno = err.raw_os_error().unwrap_or(-1);
        println!("pid={target_pid} status=err errno={errno} msg={err}");
        return 1;
    }

    let mut buf = vec![0u8; size.saturating_add(256)];
    let mut actual_size = buf.len();
    // SAFETY: `buf` is a live writable allocation of `actual_size` bytes for `KERN_PROCARGS2`.
    let rc_read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut actual_size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc_read != 0 {
        let err = io::Error::last_os_error();
        let errno = err.raw_os_error().unwrap_or(-1);
        println!("pid={target_pid} status=err errno={errno} msg={err}");
        return 1;
    }

    buf.truncate(actual_size);
    let canary_found = canary
        .as_deref()
        .is_some_and(|needle| buf.windows(needle.len()).any(|w| w == needle.as_bytes()));
    println!("pid={target_pid} status=ok len={actual_size} canary_found={canary_found}");
    0
}
