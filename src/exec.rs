//! The `exec` (task 5.1) and `shell` (task 5.2) capabilities: client-side
//! session execution against a running keeper's control socket. Both
//! share the same connect/stream/signal machinery below — `exec` is a
//! piped session with no pty, `shell` is a pty session that also puts the
//! local terminal in raw mode and forwards `SIGWINCH` as `Resize` frames.
//!
//! This is the client-side mirror of `keeper::connection`: where the
//! keeper owns the child and relays its stdio as frames, this owns the
//! local process's real stdio and relays *that* as frames, forwarding
//! SIGINT/SIGTERM/SIGHUP so `exec -- sleep 100` behaves like running
//! `sleep 100` directly (exec spec: "Ctrl-C reaches the child"). For
//! `shell`, Ctrl-C/Ctrl-Z instead reach the child as raw bytes over a raw
//! local terminal, the same way any ssh client or terminal multiplexer
//! handles job control: the remote pty's own line discipline (`ISIG`,
//! enabled by default — `session::spawn_pty` never touches it) turns them
//! into signals *inside* the sandbox without devcroft's protocol needing
//! to know about it at all.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::keeper::protocol::{self, ExitStatus, Frame, PtySize, SessionSignal, SpawnRequest};
use crate::lifecycle::{Health, StatePaths, health};

pub struct ExecRequest {
    pub cmd: String,
    pub args: Vec<String>,
    pub cwd: String,
}

pub struct ShellRequest {
    pub cwd: String,
}

/// Request to execute an explicit command inside the sandbox on a PTY sized to
/// the local terminal (`devcroft agent run`).
pub struct PtyExecRequest {
    pub cmd: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    /// See [`SpawnRequest::temp_env`].
    pub temp_env: Vec<String>,
}

/// Request to run an explicit command inside the sandbox with piped stdio
/// and no PTY (`devcroft agent acp`): `stdin` and `stdout` carry the
/// client's byte stream unchanged.
pub struct PipedExecRequest {
    pub cmd: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    /// See [`SpawnRequest::temp_env`].
    pub temp_env: Vec<String>,
    /// How long the session may run after this process's `stdin` reaches
    /// EOF. When it expires, devcroft closes the connection, and the keeper
    /// ends the session's process group as for any client that went away.
    pub eof_grace: Duration,
}

#[derive(Debug)]
pub enum ExecError {
    /// No healthy keeper for this sandbox — `up` hasn't run (or the
    /// keeper died). Auto-up is task 5.3; this layer just reports it.
    NotRunning,
    Connect(io::Error),
    /// The keeper accepted the connection but refused to spawn (exec spec
    /// doesn't cover this directly, but `session::spawn` can still fail —
    /// e.g. `cmd` doesn't exist).
    SpawnErr(String),
    Protocol(io::Error),
    Terminal(io::Error),
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExecError::NotRunning => {
                write!(f, "sandbox is not up; run `devcroft up` first")
            }
            ExecError::Connect(e) => write!(f, "connecting to keeper: {e}"),
            ExecError::SpawnErr(msg) => write!(f, "keeper refused to spawn: {msg}"),
            ExecError::Protocol(e) => write!(f, "keeper protocol error: {e}"),
            ExecError::Terminal(e) => write!(f, "configuring local terminal raw mode: {e}"),
        }
    }
}

impl std::error::Error for ExecError {}

/// Runs `req` inside `sandbox_name`'s running keeper, streaming this
/// process's own stdio and forwarding SIGINT/SIGTERM/SIGHUP to the
/// session's process group, and returns what devcroft's own exit code
/// should be: the child's exit code verbatim, or `128 + signal` if it
/// died by signal (exec spec's "Ctrl-C reaches the child" scenario: an
/// unhandled SIGINT is `128 + 2 = 130`, the same convention every POSIX
/// shell uses).
pub fn exec(sandbox_name: &str, req: &ExecRequest) -> Result<i32, ExecError> {
    let spawn_req = SpawnRequest {
        cmd: req.cmd.clone(),
        args: req.args.clone(),
        cwd: req.cwd.clone(),
        env: BTreeMap::new(),
        unset_env: Vec::new(),
        temp_env: Vec::new(),
        pty: None,
    };
    let stream = connect_and_spawn(sandbox_name, &spawn_req)?;
    stream_session(stream, false, None)
}

/// Runs `req` directly against an already-verified keeper endpoint socket
/// (used by VM transport without consulting native sandbox `StatePaths`).
pub fn exec_on_socket(socket_path: &Path, req: &ExecRequest) -> Result<i32, ExecError> {
    exec_on_socket_with_env(socket_path, req, BTreeMap::new())
}

/// Runs `req` directly against an already-verified keeper endpoint socket,
/// injecting per-session environment variables (such as VM proxy and broker
/// endpoints).
pub fn exec_on_socket_with_env(
    socket_path: &Path,
    req: &ExecRequest,
    env: BTreeMap<String, String>,
) -> Result<i32, ExecError> {
    let spawn_req = SpawnRequest {
        cmd: req.cmd.clone(),
        args: req.args.clone(),
        cwd: req.cwd.clone(),
        env,
        unset_env: Vec::new(),
        temp_env: Vec::new(),
        pty: None,
    };
    let stream = connect_and_spawn_socket(socket_path, &spawn_req)?;
    stream_session(stream, false, None)
}

/// The shell to fall back to when `$SHELL` is unset, unusable, or (own-
/// policy-baseline) simply not a path the sandbox's closure supplies.
/// Bare `"sh"`, resolved by `PATH` search inside the keeper's own
/// environment, not the absolute `/bin/sh` this used to be — `$SHELL` is
/// near-always an absolute host path (`/bin/bash`, `/usr/bin/zsh`), and
/// since devcroft excludes host toolchain access from the compiled
/// policy (`GROUPS_EXCLUDE`), an absolute host path is never reachable
/// regardless of what the project's provider closure supplies. A bare
/// name resolves against the keeper's PATH exactly the way `exec -- cargo`
/// already does, so a project that installs a shell into its closure
/// (`flox install bash`, which also provides a `bin/sh` symlink — verified
/// against a live flox environment) gets a working `devcroft shell`; a
/// project that installs none gets the same "keeper refused to spawn"
/// failure either name would have produced.
///
/// There is no way to pre-check the policy from out here — it is enforced
/// inside the keeper's own sandbox, not this (unsandboxed) client — so
/// this tries `$SHELL` first and only falls back once the keeper actually
/// refuses to spawn it, which covers both "denied by policy" and "doesn't
/// exist in the sandbox" the same way.
const FALLBACK_SHELL: &str = "sh";

/// Frames this client may queue ahead of the keeper. Stdin is read 8 KiB at a
/// time, so this holds at most about 512 KiB of unconsumed input.
const OUTGOING_QUEUE_FRAMES: usize = 64;

/// The absolute shell `up` resolved out of this sandbox's own closure and
/// recorded in `meta.json` (`crate::shell`).
///
/// This process is the *client*: it never resolves an environment, so
/// `meta.json` is the only place it can learn what shell the sandbox
/// actually has. Falling back to the bare name keeps a sandbox whose
/// `up` predates the recorded field working exactly as it did.
fn recorded_shell(sandbox_name: &str) -> Option<String> {
    let paths = StatePaths::new(sandbox_name).ok()?;
    crate::lifecycle::read_meta(&paths.meta).ok()??.shell
}

/// Runs an interactive pty shell inside `sandbox_name`'s running keeper:
/// `$SHELL` (falling back to `/bin/sh`), sized to the local terminal, with
/// this process's own terminal switched to raw mode so keystrokes —
/// including job-control characters — pass through as data rather than
/// being consumed locally, and `SIGWINCH` forwarded as `Resize` frames
/// for the "resize propagation" scenario.
pub fn shell(sandbox_name: &str, req: &ShellRequest) -> Result<i32, ExecError> {
    let fallback = recorded_shell(sandbox_name).unwrap_or_else(|| FALLBACK_SHELL.to_string());
    let requested_shell = std::env::var("SHELL").unwrap_or_else(|_| fallback.clone());
    let size = terminal_size().unwrap_or(PtySize { rows: 24, cols: 80 });
    // A pty only for a terminal, as `ssh` decides. With stdin piped or at
    // EOF, a pty kept the shell from ever seeing the end of its input: the
    // client's `StdinClosed` dropped the keeper's writer, but the master
    // stayed open, so `devcroft shell </dev/null` and a piped script without
    // an `exit` hung forever. On pipes the shell reads its script and exits
    // at EOF.
    let interactive = unsafe { libc::isatty(libc::STDIN_FILENO) } != 0;

    let spawn_req = SpawnRequest {
        cmd: requested_shell.clone(),
        args: Vec::new(),
        cwd: req.cwd.clone(),
        env: BTreeMap::new(),
        unset_env: Vec::new(),
        temp_env: Vec::new(),
        pty: interactive.then_some(size),
    };

    let stream = match connect_and_spawn(sandbox_name, &spawn_req) {
        Err(ExecError::SpawnErr(_)) if requested_shell != fallback => {
            let fallback_req = SpawnRequest {
                cmd: fallback.clone(),
                ..spawn_req
            };
            connect_and_spawn(sandbox_name, &fallback_req)?
        }
        result => result?,
    };

    // Local raw mode and forwarded-signal blocking happen inside
    // `stream_session`, strictly after `SpawnOk`, so interrupting a slow
    // spawn keeps default signal handling and `SpawnErr` renders in cooked
    // mode (`support-osc7501-terminal` 2.1).
    stream_session(stream, interactive, None)
}

/// Runs an explicit executable inside `sandbox_name`'s running keeper attached
/// to a PTY sized to the local terminal (`agent run`).
pub fn run_pty(sandbox_name: &str, req: &PtyExecRequest) -> Result<i32, ExecError> {
    let size = terminal_size().unwrap_or(PtySize { rows: 24, cols: 80 });
    // SAFETY: querying whether stdin is a terminal via libc isatty(0).
    let interactive = unsafe { libc::isatty(libc::STDIN_FILENO) } != 0;
    let spawn_req = SpawnRequest {
        cmd: req.cmd.clone(),
        args: req.args.clone(),
        cwd: req.cwd.clone(),
        env: req.env.clone(),
        unset_env: req.unset_env.clone(),
        temp_env: req.temp_env.clone(),
        pty: interactive.then_some(size),
    };
    let stream = connect_and_spawn(sandbox_name, &spawn_req)?;
    stream_session(stream, interactive, None)
}

/// Runs `req` inside `sandbox_name`'s running keeper with piped stdio and
/// no PTY, writing nothing of devcroft's own to `stdout`. After `stdin`
/// reaches EOF the session gets `req.eof_grace` to exit; then the
/// connection closes, and the keeper ends the session's process group
/// (`add-agent-editor-acp`, "ACP session lifecycle"). Returns the child's
/// exit code, or `128 + SIGTERM` when the grace period ended it.
pub fn run_piped(sandbox_name: &str, req: &PipedExecRequest) -> Result<i32, ExecError> {
    let spawn_req = SpawnRequest {
        cmd: req.cmd.clone(),
        args: req.args.clone(),
        cwd: req.cwd.clone(),
        env: req.env.clone(),
        unset_env: req.unset_env.clone(),
        temp_env: req.temp_env.clone(),
        pty: None,
    };
    let stream = connect_and_spawn(sandbox_name, &spawn_req)?;
    stream_session(stream, false, Some(req.eof_grace))
}

/// Runs an interactive or piped shell directly against an already-verified
/// keeper socket (used by VM transport without consulting native `StatePaths`).
pub fn shell_on_socket(socket_path: &Path, req: &ShellRequest) -> Result<i32, ExecError> {
    shell_on_socket_with_env(socket_path, req, BTreeMap::new(), None)
}

/// Runs an interactive or piped shell directly against an already-verified
/// keeper socket with explicit session environment overrides. `shell` is the
/// shell the sandbox recorded at `up` (a VM guest's, resolved in the native
/// order); without one it is `/bin/sh`.
pub fn shell_on_socket_with_env(
    socket_path: &Path,
    req: &ShellRequest,
    env: BTreeMap<String, String>,
    shell: Option<&str>,
) -> Result<i32, ExecError> {
    let size = terminal_size().unwrap_or(PtySize { rows: 24, cols: 80 });
    let interactive = unsafe { libc::isatty(libc::STDIN_FILENO) } != 0;

    let primary_req = SpawnRequest {
        cmd: shell.unwrap_or("/bin/sh").to_string(),
        args: Vec::new(),
        cwd: req.cwd.clone(),
        env,
        unset_env: Vec::new(),
        temp_env: Vec::new(),
        pty: interactive.then_some(size),
    };

    let stream = match connect_and_spawn_socket(socket_path, &primary_req) {
        Err(ExecError::SpawnErr(_)) => {
            let fallback_req = SpawnRequest {
                cmd: FALLBACK_SHELL.to_string(),
                ..primary_req
            };
            connect_and_spawn_socket(socket_path, &fallback_req)?
        }
        result => result?,
    };

    stream_session(stream, interactive, None)
}

/// Connects to `sandbox_name`'s keeper and sends `spawn_req`, returning
/// the connection positioned right after `SpawnOk` — ready for
/// [`stream_session`]. Split out from it so `shell`'s `$SHELL`-then-
/// `/bin/sh` fallback can retry with a fresh connection without
/// duplicating the health-check/connect/frame dance.
fn connect_and_spawn(
    sandbox_name: &str,
    spawn_req: &SpawnRequest,
) -> Result<UnixStream, ExecError> {
    let paths = StatePaths::new(sandbox_name).map_err(ExecError::Connect)?;
    match health(&paths).map_err(ExecError::Connect)? {
        Health::Healthy(_) => {}
        Health::Stale(_) | Health::None => return Err(ExecError::NotRunning),
    }
    connect_and_spawn_socket(&paths.socket, spawn_req)
}

/// Connects directly to `socket_path` and sends `spawn_req`, returning the
/// stream positioned right after `SpawnOk`.
pub fn connect_and_spawn_socket(
    socket_path: &Path,
    spawn_req: &SpawnRequest,
) -> Result<UnixStream, ExecError> {
    let mut stream = UnixStream::connect(socket_path).map_err(ExecError::Connect)?;
    protocol::write_frame(&mut stream, &Frame::Spawn(spawn_req.clone()))
        .map_err(ExecError::Protocol)?;

    match protocol::read_frame(&mut stream).map_err(ExecError::Protocol)? {
        Frame::SpawnOk { .. } => Ok(stream),
        Frame::SpawnErr { message } => Err(ExecError::SpawnErr(message)),
        other => Err(ExecError::Protocol(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected SpawnOk, got {other:?}"),
        ))),
    }
}

/// Streams stdio over an already-spawned session until `Exit`, forwarding
/// SIGINT/SIGTERM/SIGHUP (and, for `pty` sessions, `SIGWINCH` as
/// `Resize`), and returns devcroft's own exit code. Shared by `exec` and
/// `shell` — the only difference between them is which signals get
/// blocked and what a pty session does with `SIGWINCH`.
fn stream_session(
    stream: UnixStream,
    pty: bool,
    eof_grace: Option<Duration>,
) -> Result<i32, ExecError> {
    // Block the forwarded signals on this (main) thread *before* enabling raw
    // mode or spawning any other thread, so the mask — and with it, "a
    // dedicated thread handles these signals, nothing dies from the default
    // disposition" — is inherited by all threads (same technique as the
    // keeper's shutdown handler in src/bin/devcroft.rs).
    let signal_set = block_forwarded_signals(pty);

    // Enable raw mode only after `SpawnOk` and after blocking signals,
    // failing the session rather than running in cooked mode if `tcsetattr`
    // fails, and restoring the original terminal attributes via `Drop` on
    // every observable exit.
    let _raw_mode = if pty {
        Some(RawModeGuard::enable().map_err(ExecError::Terminal)?)
    } else {
        None
    };

    let write_half = stream.try_clone().map_err(ExecError::Connect)?;
    // Held by the signal forwarder so it can end the session from this side
    // (see `spawn_signal_forwarder`), and the code that ending reports.
    let giving_up = stream.try_clone().map_err(ExecError::Connect)?;
    let ended_by_signal = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
    let mut read_half = stream;

    // Bounded, so stdin the session does not consume (`yes | devcroft exec
    // sleep 100`) stalls the stdin read rather than growing this process.
    let (tx, rx) = mpsc::sync_channel::<Frame>(OUTGOING_QUEUE_FRAMES);
    let writer_handle = {
        let mut w = write_half;
        thread::spawn(move || {
            for frame in rx {
                if protocol::write_frame(&mut w, &frame).is_err() {
                    break;
                }
            }
        })
    };

    let on_eof = match eof_grace {
        Some(grace) => Some(EofGrace {
            grace,
            connection: stream_clone(&giving_up)?,
            ended_by_signal: ended_by_signal.clone(),
        }),
        None => None,
    };
    spawn_stdin_pump(tx.clone(), on_eof);
    spawn_signal_forwarder(
        signal_set,
        tx.clone(),
        pty,
        giving_up,
        ended_by_signal.clone(),
    );
    drop(tx);

    let exit_code = loop {
        match protocol::read_frame(&mut read_half) {
            Ok(Frame::Stdout(bytes)) => {
                let _ = io::stdout().write_all(&bytes);
                let _ = io::stdout().flush();
            }
            Ok(Frame::Stderr(bytes)) => {
                let _ = io::stderr().write_all(&bytes);
                let _ = io::stderr().flush();
            }
            Ok(Frame::Exit(status)) => break exit_code_from(status),
            Ok(_) => {} // no other frame is expected once a session is running
            // Connection dropped before Exit arrived: either the keeper went
            // away, or this side gave up on a session that ignored a
            // forwarded termination signal.
            Err(_) => {
                break match ended_by_signal.load(std::sync::atomic::Ordering::SeqCst) {
                    0 => 1,
                    signal => 128 + signal,
                };
            }
        }
    };

    // Deliberately not joined: `spawn_signal_forwarder`'s thread blocks in
    // `sigwait` for as long as this process runs and holds its own `tx`
    // clone the whole time, so the channel never closes and
    // `writer_handle`'s `for frame in rx` loop never ends on its own —
    // joining here would deadlock forever waiting for a frame that's
    // already been sent. Nothing is lost: by the time `Exit` has arrived
    // there is nothing left worth writing, and the CLI process exits
    // immediately after this returns, which reclaims both threads anyway.
    drop(writer_handle);
    Ok(exit_code)
}

fn exit_code_from(status: ExitStatus) -> i32 {
    if let Some(code) = status.code {
        code
    } else if let Some(signal) = status.signal {
        128 + signal
    } else {
        1
    }
}

/// What a piped session does once `stdin` reaches EOF: wait `grace`, then
/// end the session from this side, reporting it as ended by `SIGTERM`.
struct EofGrace {
    grace: Duration,
    connection: UnixStream,
    ended_by_signal: std::sync::Arc<std::sync::atomic::AtomicI32>,
}

fn stream_clone(stream: &UnixStream) -> Result<UnixStream, ExecError> {
    stream.try_clone().map_err(ExecError::Connect)
}

fn spawn_stdin_pump(tx: mpsc::SyncSender<Frame>, on_eof: Option<EofGrace>) {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match io::stdin().read(&mut buf) {
                Ok(n) if n > 0 => {
                    if tx.send(Frame::Stdin(buf[..n].to_vec())).is_err() {
                        return;
                    }
                }
                // EOF, or a read error, which ends input the same way.
                _ => {
                    // The grace runs from EOF on its own thread: the queue is
                    // bounded, so a session that never reads its stdin can
                    // block the send below for good.
                    if let Some(eof) = on_eof {
                        thread::spawn(move || {
                            thread::sleep(eof.grace);
                            eof.ended_by_signal
                                .store(libc::SIGTERM, std::sync::atomic::Ordering::SeqCst);
                            let _ = eof.connection.shutdown(std::net::Shutdown::Both);
                        });
                    }
                    let _ = tx.send(Frame::StdinClosed);
                    return;
                }
            }
        }
    });
}

/// Blocks SIGINT/SIGTERM/SIGHUP, plus SIGWINCH when `pty` (resize
/// propagation only matters for a pty session; a piped `exec` has no
/// terminal to resize).
fn block_forwarded_signals(pty: bool) -> libc::sigset_t {
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGHUP);
        if pty {
            libc::sigaddset(&mut set, libc::SIGWINCH);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
    set
}

/// Forwards SIGINT/SIGTERM/SIGHUP to the session, as the exec spec requires.
///
/// **And stops waiting on a session that ignores a termination.** SIGTERM
/// and SIGHUP are forwarded, and if the session has not exited a grace
/// period later, this side drops the connection and the client exits
/// `128 + signal`; the keeper then reaps the session, which the spec also
/// requires of a client that went away. Without it a client was unkillable
/// short of SIGKILL whenever the session ignored the signal, and an
/// interactive shell always ignores SIGTERM: `timeout 20 devcroft shell`
/// was still running five minutes later.
fn spawn_signal_forwarder(
    set: libc::sigset_t,
    tx: mpsc::SyncSender<Frame>,
    pty: bool,
    connection: UnixStream,
    ended_by_signal: std::sync::Arc<std::sync::atomic::AtomicI32>,
) {
    thread::spawn(move || {
        loop {
            let mut received: libc::c_int = 0;
            let ret = unsafe { libc::sigwait(&set, &mut received) };
            if ret != 0 {
                return;
            }
            if pty && received == libc::SIGWINCH {
                // A resize that does not fit is dropped: the next SIGWINCH
                // carries the then-current size anyway.
                if let Some(size) = terminal_size()
                    && let Err(mpsc::TrySendError::Disconnected(_)) =
                        tx.try_send(Frame::Resize(size))
                {
                    return;
                }
                continue;
            }
            let signal = match received {
                libc::SIGINT => SessionSignal::Int,
                libc::SIGTERM => SessionSignal::Term,
                libc::SIGHUP => SessionSignal::Hup,
                _ => continue,
            };
            // Never block here: queued stdin the session is not reading can
            // fill the channel, and this thread must still be able to end
            // the session. A signal that cannot be queued cannot be
            // delivered in order, so it ends the session the way TERM does.
            let undeliverable = match tx.try_send(Frame::Signal(signal)) {
                Ok(()) => false,
                Err(mpsc::TrySendError::Full(_)) => true,
                Err(mpsc::TrySendError::Disconnected(_)) => return,
            };
            if undeliverable || received == libc::SIGTERM || received == libc::SIGHUP {
                let connection = connection.try_clone();
                let ended = ended_by_signal.clone();
                thread::spawn(move || {
                    thread::sleep(crate::lifecycle::GRACE_PERIOD);
                    ended.store(received, std::sync::atomic::Ordering::SeqCst);
                    if let Ok(c) = connection {
                        let _ = c.shutdown(std::net::Shutdown::Both);
                    }
                });
            }
        }
    });
}

/// Reads the local terminal's current window size via `TIOCGWINSZ` on
/// stdout, or `None` if it isn't attached to one (a closed size — 0 rows
/// or columns — counts as "no terminal" too, matching what the ioctl
/// returns for a redirected/non-tty fd on some platforms instead of an
/// outright error).
fn terminal_size() -> Option<PtySize> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) } != 0 {
        return None;
    }
    if ws.ws_row == 0 || ws.ws_col == 0 {
        return None;
    }
    Some(PtySize {
        rows: ws.ws_row,
        cols: ws.ws_col,
    })
}

/// Puts the terminal on `fd` into raw mode (no echo, no line buffering, no
/// signal-generating control characters — `shell`'s pty and the sandboxed
/// shell's own line discipline own all of that now) for the scope of this
/// guard, retrying `EINTR`, failing on any other `tcgetattr`/`tcsetattr`
/// error, and restoring the original terminal settings on drop. A no-op when
/// `fd` is not a TTY.
struct RawModeGuard {
    fd: libc::c_int,
    original: Option<libc::termios>,
}

fn tcgetattr_retry(fd: libc::c_int) -> io::Result<libc::termios> {
    // SAFETY: zero-initialized `libc::termios` is valid to pass to `tcgetattr`.
    let mut term: libc::termios = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `fd` is a valid open descriptor and `&mut term` points to initialized stack memory.
        if unsafe { libc::tcgetattr(fd, &mut term) } == 0 {
            return Ok(term);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn tcsetattr_retry(fd: libc::c_int, term: &libc::termios) -> io::Result<()> {
    loop {
        // SAFETY: `fd` is an open descriptor and `term` is a valid initialized `libc::termios`.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, term) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

impl RawModeGuard {
    fn enable() -> io::Result<Self> {
        Self::enable_on_fd(libc::STDIN_FILENO)
    }

    fn enable_on_fd(fd: libc::c_int) -> io::Result<Self> {
        // SAFETY: `isatty` has no preconditions beyond passing a `c_int` fd.
        if unsafe { libc::isatty(fd) } == 0 {
            return Ok(RawModeGuard { fd, original: None });
        }
        let original = tcgetattr_retry(fd)?;
        let mut raw = original;
        // SAFETY: `raw` is a valid initialized `libc::termios`.
        unsafe { libc::cfmakeraw(&mut raw) };
        tcsetattr_retry(fd, &raw)?;
        Ok(RawModeGuard {
            fd,
            original: Some(original),
        })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if let Some(term) = &self.original {
            let _ = tcsetattr_retry(self.fd, term);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keeper::{Keeper, LocalSessionBackend};
    use std::sync::Arc;

    /// `exec()` insists on a `Healthy` pidfile+socket before it ever
    /// tries the actual session protocol — the test below exercises that
    /// protocol directly against a real (test-local) `Keeper` instead of
    /// going through `exec()`, which would otherwise require faking a
    /// pidfile that points at *this* test process.
    #[test]
    fn exit_code_prefers_code_over_signal() {
        assert_eq!(
            exit_code_from(ExitStatus {
                code: Some(0),
                signal: None
            }),
            0
        );
        assert_eq!(
            exit_code_from(ExitStatus {
                code: Some(42),
                signal: None
            }),
            42
        );
    }

    #[test]
    fn exit_code_from_signal_matches_shell_convention() {
        // SIGINT = 2, and this is exactly the exec spec's "Ctrl-C reaches
        // the child" scenario: devcroft exits 130.
        assert_eq!(
            exit_code_from(ExitStatus {
                code: None,
                signal: Some(libc::SIGINT)
            }),
            130
        );
    }

    #[test]
    fn exit_code_falls_back_to_one_when_neither_is_set() {
        assert_eq!(
            exit_code_from(ExitStatus {
                code: None,
                signal: None
            }),
            1
        );
    }

    /// `cargo test` runs with stdout captured (a pipe, not a tty) unless
    /// `--nocapture` is passed *and* the run is itself interactive — skip
    /// rather than assert in that case so this isn't flaky depending on
    /// how it's invoked.
    #[test]
    fn terminal_size_is_none_without_a_tty() {
        if unsafe { libc::isatty(libc::STDOUT_FILENO) } != 0 {
            return;
        }
        assert_eq!(terminal_size(), None);
    }

    #[test]
    fn raw_mode_guard_is_a_no_op_without_a_tty() {
        if unsafe { libc::isatty(libc::STDIN_FILENO) } != 0 {
            return;
        }
        let guard = RawModeGuard::enable().unwrap();
        assert!(guard.original.is_none());
        drop(guard); // must not panic with nothing to restore
    }

    #[test]
    fn raw_mode_guard_enables_raw_mode_on_pty_and_restores_on_drop() {
        let pty = crate::keeper::pty::open_pty(&PtySize { rows: 24, cols: 80 }).unwrap();
        let slave_fd = pty.slave_fd;
        let before = tcgetattr_retry(slave_fd).unwrap();
        assert_ne!(
            before.c_lflag & libc::ICANON,
            0,
            "pty should start canonical"
        );

        {
            let guard = RawModeGuard::enable_on_fd(slave_fd).unwrap();
            assert!(guard.original.is_some());
            let during = tcgetattr_retry(slave_fd).unwrap();
            assert_eq!(during.c_lflag & (libc::ICANON | libc::ECHO), 0);
        }

        let after = tcgetattr_retry(slave_fd).unwrap();
        // Darwin sets/clears `PENDIN` as internal tty discipline state across tcsetattr.
        assert_eq!(
            after.c_lflag & !libc::PENDIN,
            before.c_lflag & !libc::PENDIN
        );
        assert_ne!(after.c_lflag & (libc::ICANON | libc::ECHO | libc::ISIG), 0);
        assert_eq!(after.c_iflag, before.c_iflag);
        assert_eq!(after.c_oflag, before.c_oflag);
        // SAFETY: `slave_fd` is owned by this test until closed here.
        unsafe { libc::close(slave_fd) };
    }

    #[test]
    fn tcsetattr_retry_fails_cleanly_on_bad_fd() {
        assert!(tcsetattr_retry(-1, &unsafe { std::mem::zeroed() }).is_err());
    }

    /// End-to-end against a real (in-process, unrestricted) `Keeper` —
    /// not a real keeper *process* under nono, see `tests/exec_up.rs` for
    /// that — driving the exact same wire protocol `exec()` uses so this
    /// exercises the real framing/spawn/exit path without needing
    /// `up`/nono/flox.
    #[test]
    fn protocol_roundtrip_against_a_real_keeper() {
        let sock_path =
            std::env::temp_dir().join(format!("devcroft-exec-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
        thread::spawn(move || {
            let _ = Keeper::new(listener, Arc::new(LocalSessionBackend)).serve();
        });

        let mut client = UnixStream::connect(&sock_path).unwrap();
        protocol::write_frame(
            &mut client,
            &Frame::Spawn(SpawnRequest {
                cmd: "sh".to_string(),
                args: vec!["-c".to_string(), "echo hi; exit 3".to_string()],
                cwd: "/".to_string(),
                env: BTreeMap::new(),
                unset_env: Vec::new(),
                temp_env: Vec::new(),
                pty: None,
            }),
        )
        .unwrap();
        match protocol::read_frame(&mut client).unwrap() {
            Frame::SpawnOk { .. } => {}
            other => panic!("expected SpawnOk, got {other:?}"),
        }

        let mut out = Vec::new();
        let code = loop {
            match protocol::read_frame(&mut client).unwrap() {
                Frame::Stdout(bytes) => out.extend_from_slice(&bytes),
                Frame::Exit(status) => break exit_code_from(status),
                other => panic!("unexpected frame: {other:?}"),
            }
        };

        assert_eq!(String::from_utf8_lossy(&out), "hi\n");
        assert_eq!(code, 3);

        drop(client);
        let _ = std::fs::remove_file(&sock_path);
    }
}
