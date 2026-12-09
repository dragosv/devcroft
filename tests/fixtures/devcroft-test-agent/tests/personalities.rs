use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devcroft-test-agent"))
}

fn scratch(tag: &str) -> PathBuf {
    let dir = PathBuf::from(format!("/tmp/dc-ta-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn open_pty(rows: u16, cols: u16) -> (OwnedFd, OwnedFd) {
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: valid pointers for `openpty` and `winsize`; null name/termios permitted by POSIX/Darwin.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &ws as *const libc::winsize as *mut libc::winsize,
        )
    };
    assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
    // SAFETY: `openpty` returned two fresh owned descriptors.
    unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
}

fn read_until_eof_or(fd: RawFd, timeout: Duration, needle: Option<&[u8]>) -> Vec<u8> {
    let mut out = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(n) = needle
            && out.windows(n.len()).any(|w| w == n)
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
        // SAFETY: valid pollfd on open fd.
        let n = unsafe { libc::poll(&mut pfd, 1, rem.as_millis().min(200) as i32) };
        if n <= 0 {
            continue;
        }
        let mut buf = [0u8; 512];
        // SAFETY: reads into valid stack buffer from open fd.
        let got = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if got <= 0 {
            break;
        }
        out.extend_from_slice(&buf[..got as usize]);
    }
    out
}

#[test]
fn cli_pty_reports_tty_and_echoes_on_pty() {
    let dir = scratch("cli-pty");
    let wrote = dir.join("written.txt");

    // Non-TTY via pipe, dispatched by argv[1].
    let pipe_out = Command::new(bin_path())
        .args([
            "cli-pty",
            "--json",
            "--write-file",
            wrote.to_str().unwrap(),
            "",
            "--exit",
            "0",
        ])
        .output()
        .unwrap();
    assert!(pipe_out.status.success());
    let text = String::from_utf8_lossy(&pipe_out.stdout);
    assert!(text.contains("\"isatty_stdout\":false"), "{text}");
    assert_eq!(fs::read_to_string(&wrote).unwrap(), "");

    // Empty write check with content.
    let wrote2 = dir.join("written2.txt");
    let out2 = Command::new(bin_path())
        .args([
            "cli-pty",
            "--write-file",
            wrote2.to_str().unwrap(),
            "hello-01",
            "--exit",
            "7",
        ])
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(7));
    assert_eq!(fs::read_to_string(&wrote2).unwrap(), "hello-01");

    // PTY with winsize 37x111 and multicall argv[0] dispatch.
    let symlink = dir.join("cli-pty");
    std::os::unix::fs::symlink(bin_path(), &symlink).unwrap();
    let (master, slave) = open_pty(37, 111);
    let slave_in = slave.try_clone().unwrap();
    let slave_out = slave.try_clone().unwrap();
    let slave_err = slave;
    let mut cmd = Command::new(&symlink);
    cmd.stdin(Stdio::from(slave_in))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave_err));
    // SAFETY: child sets controlling session cleanly before exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().unwrap();
    let data = read_until_eof_or(master.as_raw_fd(), Duration::from_secs(3), Some(b"SHELL="));
    let _ = child.wait().unwrap();
    let pty_text = String::from_utf8_lossy(&data);
    assert!(pty_text.contains("isatty_stdout=true"), "{pty_text}");
    assert!(pty_text.contains("rows=37"), "{pty_text}");
    assert!(pty_text.contains("cols=111"), "{pty_text}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn osc7501_emits_query_and_receives_newline_free_reply() {
    let dir = scratch("osc7501");
    let report = dir.join("reply.txt");
    let (master, slave) = open_pty(24, 80);
    let slave_in = slave.try_clone().unwrap();
    let slave_out = slave.try_clone().unwrap();
    let slave_err = slave;

    let mut child = Command::new(bin_path())
        .args([
            "osc7501",
            "--emit",
            "working",
            "--expect-reply",
            "--timeout-ms",
            "3000",
            "--report",
            report.to_str().unwrap(),
        ])
        .stdin(Stdio::from(slave_in))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave_err))
        .spawn()
        .unwrap();

    let seen = read_until_eof_or(
        master.as_raw_fd(),
        Duration::from_secs(3),
        Some(b"\x1b]7501;?\x1b\\"),
    );
    assert!(
        seen.windows(8).any(|w| w == b"\x1b]7501;?"),
        "query missing: {:?}",
        String::from_utf8_lossy(&seen)
    );
    assert!(
        seen.windows(14).any(|w| w == b"\x1b]7501;working"),
        "emit missing: {:?}",
        String::from_utf8_lossy(&seen)
    );

    let reply =
        b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\";
    // SAFETY: writes reply directly to PTY master fd without newline.
    let written = unsafe {
        libc::write(
            master.as_raw_fd(),
            reply.as_ptr().cast::<libc::c_void>(),
            reply.len(),
        )
    };
    assert_eq!(written as usize, reply.len());

    let status = child.wait().unwrap();
    assert!(status.success(), "osc7501 exited with {status}");
    let rep = fs::read_to_string(&report).unwrap();
    assert!(rep.contains("timed_out=false"), "{rep}");
    assert!(rep.contains("states=idle,working,done"), "{rep}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn proc_tree_setsid_double_fork_and_inherited_stdio() {
    let dir = scratch("proctree");

    // setsid child
    let pidfile1 = dir.join("setsid.pid");
    let out1 = Command::new(bin_path())
        .args([
            "proc-tree",
            "--setsid",
            "--close-stdio",
            "--pidfile",
            pidfile1.to_str().unwrap(),
            "--sleep-ms",
            "15000",
        ])
        .output()
        .unwrap();
    assert!(out1.status.success());
    let deadline = Instant::now() + Duration::from_secs(3);
    while !pidfile1.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let pid1: i32 = fs::read_to_string(&pidfile1)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid1 > 0);
    // SAFETY: terminates the spawned test child by pid.
    unsafe { libc::kill(pid1, libc::SIGKILL) };

    // double-fork orphan grandchild
    let pidfile2 = dir.join("double.pid");
    let out2 = Command::new(bin_path())
        .args([
            "proc-tree",
            "--double-fork",
            "--close-stdio",
            "--pidfile",
            pidfile2.to_str().unwrap(),
            "--sleep-ms",
            "15000",
        ])
        .output()
        .unwrap();
    assert!(out2.status.success());
    let deadline2 = Instant::now() + Duration::from_secs(3);
    while !pidfile2.exists() && Instant::now() < deadline2 {
        std::thread::sleep(Duration::from_millis(20));
    }
    let pid2: i32 = fs::read_to_string(&pidfile2)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid2 > 0);
    // SAFETY: terminates the spawned test grandchild by pid.
    unsafe { libc::kill(pid2, libc::SIGKILL) };

    // inherited-stdio holds pipe open until child exits.
    let marker3 = dir.join("stdio.marker");
    let out3 = Command::new(bin_path())
        .args([
            "proc-tree",
            "--inherited-stdio",
            "--hold-ms",
            "150",
            "--marker",
            marker3.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out3.status.success());
    assert!(
        marker3.exists(),
        "inherited-stdio child did not finish before pipe EOF"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sentinel_writes_marker_to_explicit_and_env_paths() {
    let dir = scratch("sentinel");
    let m1 = dir.join("m1.txt");
    let m2 = dir.join("m2.txt");

    let out1 = Command::new(bin_path())
        .args(["sentinel", "--marker", m1.to_str().unwrap(), "--exit", "3"])
        .output()
        .unwrap();
    assert_eq!(out1.status.code(), Some(3));
    assert!(fs::read_to_string(&m1).unwrap().contains("pid="));

    let out2 = Command::new(bin_path())
        .arg("sentinel")
        .env("DEVCROFT_SENTINEL_MARKER", &m2)
        .output()
        .unwrap();
    assert!(out2.status.success());
    assert!(fs::read_to_string(&m2).unwrap().contains("pid="));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cred_echo_reports_out_of_band_and_stays_silent_on_stdout() {
    let dir = scratch("credecho");
    let rep_file = dir.join("report.txt");
    let sock_path = dir.join("report.sock");
    let unix_listener = UnixListener::bind(&sock_path).unwrap();
    let unix_thread = std::thread::spawn(move || {
        let (mut stream, _) = unix_listener.accept().unwrap();
        let mut s = String::new();
        stream.read_to_string(&mut s).unwrap();
        s
    });

    let tcp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp_port = tcp_listener.local_addr().unwrap().port();
    let tcp_thread = std::thread::spawn(move || {
        let (mut stream, _) = tcp_listener.accept().unwrap();
        let mut buf = [0u8; 2048];
        let n = stream.read(&mut buf).unwrap();
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        String::from_utf8_lossy(&buf[..n]).into_owned()
    });

    let out = Command::new(bin_path())
        .args([
            "cred-echo",
            "--var",
            "TEST_CRED_SECRET",
            "--report-file",
            rep_file.to_str().unwrap(),
            "--report-unix",
            sock_path.to_str().unwrap(),
            "--http-post",
            &format!("127.0.0.1:{tcp_port}"),
            "/v1/chat/completions",
            "--header-env",
            "x-api-key=TEST_CRED_SECRET",
        ])
        .env("TEST_CRED_SECRET", "oob-secret-xyz")
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("oob-secret-xyz"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("oob-secret-xyz"));

    let file_rep = fs::read_to_string(&rep_file).unwrap();
    assert!(
        file_rep.contains("env:TEST_CRED_SECRET=oob-secret-xyz"),
        "{file_rep}"
    );
    assert!(
        file_rep.contains("http_status:HTTP/1.1 200 OK"),
        "{file_rep}"
    );

    let unix_rep = unix_thread.join().unwrap();
    assert_eq!(unix_rep, file_rep);

    let http_seen = tcp_thread.join().unwrap();
    assert!(
        http_seen
            .to_ascii_lowercase()
            .contains("x-api-key: oob-secret-xyz"),
        "{http_seen}"
    );

    let _ = fs::remove_dir_all(&dir);
}
