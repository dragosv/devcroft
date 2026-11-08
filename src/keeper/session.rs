//! Spawns the child process behind a session, in either mode a
//! `SpawnRequest` can ask for (task 4.1). Both modes make the child its
//! own process-group leader so `kill(-pgid, sig)` (registry.rs) reaches
//! the whole job without any risk of hitting the keeper itself.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

use super::protocol::{PtySize, SpawnRequest};
use super::pty;

pub struct SpawnedSession {
    pub child: Child,
    pub pgid: libc::pid_t,
    pub stdin: Option<Box<dyn Write + Send>>,
    pub stdout: Box<dyn Read + Send>,
    pub stderr: Option<Box<dyn Read + Send>>,
    /// `Some` only for pty sessions; `connection::handle` uses it to
    /// service `Resize` frames.
    pub resize_handle: Option<File>,
}

/// How a session actually comes into being. The `process` tier's keeper
/// (and the ssh server, whichever tier it runs under) drive every session
/// through this trait rather than calling `spawn` directly, so a
/// hardened backend with a native exec-into primitive (e.g. `runsc exec`)
/// can supply its own implementation — in its own module — without
/// `connection.rs`/`pty.rs`/`protocol.rs`/`registry.rs` or the ssh
/// channel handling ever needing to know which one is in play. Session
/// semantics (exec, shell, pty, signals, exit codes) come along for free
/// because none of that code touches the spawn mechanism directly.
pub trait SessionBackend: Send + Sync {
    fn spawn(&self, req: &SpawnRequest) -> io::Result<SpawnedSession>;
}

/// What the provider's activation script changed in its own environment,
/// applied to everything the keeper starts after it: sessions, devcroft's
/// own later hooks, and the service supervisor.
///
/// **Why this exists.** The activation script (flox's `[hook].on-activate`,
/// devenv's `enterShell`) runs inside the sandbox in its own shell, which
/// exits; what it `export`ed went with it. So `LOCALE_ARCHIVE`, `MANPATH`,
/// or a flox hook's `CARGO_HOME` never reached a session, although the
/// design counted on the hook to restore them. Measured unset in a real
/// devenv session on Linux (`add-devenv-provider` 5b.2).
///
/// **An overlay applied at spawn, not `set_var` on the keeper.** By the
/// time hooks run the keeper already has relay threads, and mutating the
/// environment of a process with other threads is unsound.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EnvOverlay {
    pub set: std::collections::BTreeMap<String, String>,
    pub unset: Vec<String>,
}

static ACTIVATION_ENV: std::sync::OnceLock<EnvOverlay> = std::sync::OnceLock::new();
static PROTECTED_ENV_VARS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Records brokered placeholder and credential variable names that an activation
/// script overlay must never overwrite or unset (`add-agent-packages` Task 3.3).
pub fn set_protected_env_vars(vars: Vec<String>) {
    let _ = PROTECTED_ENV_VARS.set(vars);
}

/// Record the activation script's changes, once per keeper. A second call
/// is ignored: the keeper runs its activation script once.
pub fn set_activation_env(mut overlay: EnvOverlay) {
    if let Some(protected) = PROTECTED_ENV_VARS.get() {
        for var in protected {
            overlay.set.remove(var);
        }
        overlay.unset.retain(|v| !protected.contains(v));
    }
    let _ = ACTIVATION_ENV.set(overlay);
}

/// Applied before the request's own `env`, so an explicit per-session
/// value still wins over what activation set.
fn apply_activation_env(cmd: &mut Command) {
    // devcroft's own plumbing is the keeper's, never a session's: the keeper
    // reads these after it has threads, so it cannot remove them from its own
    // environment, and they were reaching every process in the sandbox
    // (measured: `DEVCROFT_PROXY_SOCKET`, the relay port, the services root,
    // the resolved shell). Nothing inside reads them; `own-sandbox-
    // environment`'s rule is that what the sandbox sees is decided. By name,
    // not prefix: a project's own `DEVCROFT_*` variables are its own.
    for (name, _) in std::env::vars_os() {
        if super::environment::is_keeper_internal(&name.to_string_lossy()) {
            cmd.env_remove(name);
        }
    }
    apply_overlay(cmd, ACTIVATION_ENV.get(), |own| {
        crate::runtime::redirect::child_vars(own)
    });
}

/// The activation overlay, then the exec redirect. In this order: an
/// activation script run by a shell that drops `DYLD_*` (Apple's `/bin/sh`)
/// or that unsets it must not take the redirect away from every session
/// (measured with the variables in the keeper's own environment, mise).
fn apply_overlay(
    cmd: &mut Command,
    overlay: Option<&EnvOverlay>,
    redirect: impl Fn(Option<std::ffi::OsString>) -> Vec<(&'static str, std::ffi::OsString)>,
) {
    if let Some(overlay) = overlay {
        for name in &overlay.unset {
            cmd.env_remove(name);
        }
        cmd.envs(&overlay.set);
    }
    // The exec redirect (`add-macos-exec-redirect` D3), on children only:
    // this process must never load it (`runtime::redirect::KEEPER_LIB_VAR`).
    let insert = crate::runtime::redirect::INSERT_VAR;
    let own = match cmd.get_envs().find(|(k, _)| *k == insert) {
        Some((_, value)) => value.map(std::ffi::OsStr::to_owned),
        None => std::env::var_os(insert),
    };
    cmd.envs(redirect(own));
}

/// Local fork/exec — today's only backend, and the `process` tier's.
pub struct LocalSessionBackend;

impl SessionBackend for LocalSessionBackend {
    fn spawn(&self, req: &SpawnRequest) -> io::Result<SpawnedSession> {
        spawn(req)
    }
}

pub fn spawn(req: &SpawnRequest) -> io::Result<SpawnedSession> {
    match &req.pty {
        Some(size) => spawn_pty(req, size),
        None => spawn_piped(req),
    }
}

/// Resets SIGINT/SIGQUIT/SIGTERM/SIGHUP to `SIG_DFL` *and* unblocks them,
/// the same thing every job-control shell does before exec'ing a
/// foreground command. Without this, whatever the keeper itself
/// inherited — e.g. `SIG_IGN` disposition, or the signals sitting in its
/// *blocked* mask — would leak into every spawned session. Both are
/// inherited across fork/exec independently, and either one alone is
/// enough to silently swallow forwarded signals the client explicitly
/// asked to send (connection.rs's `Frame::Signal` -> `kill(-pgid, sig)`):
/// a process with the disposition ignored just has the kernel drop the
/// signal before delivery, and a process with it blocked has the kernel
/// mark it pending forever since ordinary programs like `sleep` never
/// unblock signals themselves — either way the process runs to
/// completion oblivious to it. A non-interactive ancestor shell (CI
/// runner, editor task, container entrypoint) commonly leaves both in
/// this state for exactly this signal set.
///
/// SAFETY: `signal(3)` and `pthread_sigmask(3)` are async-signal-safe and
/// only touch this (freshly forked, single-threaded, about to exec)
/// child's own disposition table and mask.
unsafe fn reset_forwarded_signal_dispositions() {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP] {
            libc::signal(sig, libc::SIG_DFL);
            libc::sigaddset(&mut set, sig);
        }
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

/// `req`'s program, before its arguments, with what activation left and the
/// redirect. The keeper's own exec is redirected here, since the keeper does
/// not load the library (`runtime::redirect::rewrite`).
fn command(req: &SpawnRequest) -> Command {
    let path = req
        .env
        .get("PATH")
        .cloned()
        .or_else(|| ACTIVATION_ENV.get()?.set.get("PATH").cloned())
        .or_else(|| std::env::var("PATH").ok());
    let cwd = crate::runtime::redirect::temp_path(std::path::Path::new(&req.cwd));
    let mut cmd = match crate::runtime::redirect::rewrite(&req.cmd, &cwd, path.as_deref()) {
        Some(rewrite) => {
            use std::os::unix::process::CommandExt;
            let mut cmd = Command::new(rewrite.program);
            cmd.arg0(rewrite.arg0).args(rewrite.args);
            cmd
        }
        None => Command::new(&req.cmd),
    };
    cmd.current_dir(cwd);
    apply_activation_env(&mut cmd);
    cmd
}

/// Applies the session's `args`, `env` overlay, and `unset_env` removals
/// after the activation overlay so `reserved_env` and `[agent] strip_runtime_env`
/// never leak from the keeper or activation into an agent process.
fn apply_session_args_and_env(cmd: &mut Command, req: &SpawnRequest) {
    cmd.args(&req.args).envs(&req.env);
    for var in &req.unset_env {
        cmd.env_remove(var);
    }
    if !req.temp_env.is_empty()
        && let Some(tmpdir) = session_tmpdir(cmd)
    {
        for var in &req.temp_env {
            cmd.env(var, &tmpdir);
        }
    }
}

/// The `TMPDIR` the session will see: the activation overlay's, where `up`
/// put the sandbox's own temp directory, else the keeper's inherited one.
fn session_tmpdir(cmd: &Command) -> Option<std::ffi::OsString> {
    match cmd.get_envs().find(|(k, _)| *k == "TMPDIR") {
        Some((_, value)) => value.map(ToOwned::to_owned),
        None => std::env::var_os("TMPDIR"),
    }
}

fn spawn_piped(req: &SpawnRequest) -> io::Result<SpawnedSession> {
    let mut cmd = command(req);
    apply_session_args_and_env(&mut cmd, req);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: setpgid(0, 0) and signal(2, SIG_DFL) are async-signal-safe
    // and touch only the child's own (freshly forked, single-threaded)
    // process state.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            reset_forwarded_signal_dispositions();
            Ok(())
        });
    }

    let mut child = cmd.spawn().map_err(|e| spawn_failure(e, req, "spawning"))?;
    let pgid = child.id() as libc::pid_t;
    let stdin = child
        .stdin
        .take()
        .map(|s| Box::new(s) as Box<dyn Write + Send>);
    let stdout = Box::new(child.stdout.take().expect("stdout piped")) as Box<dyn Read + Send>;
    let stderr = child
        .stderr
        .take()
        .map(|s| Box::new(s) as Box<dyn Read + Send>);

    Ok(SpawnedSession {
        child,
        pgid,
        stdin,
        stdout,
        stderr,
        resize_handle: None,
    })
}

/// `e` with the step and the path it was about. A session spawn has
/// three places to fail with the same errno — the pty, the program, the
/// working directory — and "keeper refused to spawn: No such file or
/// directory" names none of them; five CI runs on a Linux host were read
/// before this existed.
/// A failed spawn, saying which of its two inputs was missing. `ENOENT`
/// comes back the same for a program that does not exist and a working
/// directory that does not, and the old message ("spawning \"sh\" in
/// /project: No such file or directory") read as the directory missing
/// when it was the program: an environment that provides no `sh` on its
/// `PATH`, which is a property of the environment, not a failure of the
/// sandbox.
fn spawn_failure(e: io::Error, req: &SpawnRequest, step: &str) -> io::Error {
    if e.kind() == io::ErrorKind::NotFound {
        let cwd = crate::runtime::redirect::temp_path(std::path::Path::new(&req.cwd));
        if !cwd.is_dir() {
            return io::Error::new(
                e.kind(),
                format!(
                    "{step} {:?}: its working directory {} does not exist in the sandbox",
                    req.cmd,
                    cwd.display()
                ),
            );
        }
        if !req.cmd.contains('/') {
            let shell = std::env::var("DEVCROFT_SHELL").ok();
            return io::Error::new(
                e.kind(),
                format!(
                    "{step} {:?}: not found on the sandbox's PATH; this environment does not \
                     provide it{}",
                    req.cmd,
                    match shell {
                        Some(sh) =>
                            format!(" (devcroft's own shell is {sh}, which `devcroft shell` uses)"),
                        None => String::new(),
                    }
                ),
            );
        }
    }
    spawn_ctx(
        e,
        &format!("{step} {:?} in", req.cmd),
        &crate::runtime::redirect::temp_path(std::path::Path::new(&req.cwd)),
    )
}

fn spawn_ctx(e: io::Error, step: &str, what: &std::path::Path) -> io::Error {
    io::Error::new(e.kind(), format!("{step} {}: {e}", what.display()))
}

fn spawn_pty(req: &SpawnRequest, size: &PtySize) -> io::Result<SpawnedSession> {
    let opened = pty::open_pty(size)
        .map_err(|e| spawn_ctx(e, "openpty", std::path::Path::new("/dev/ptmx")))?;
    let stdout_handle = opened.master.try_clone()?;
    let resize_handle = opened.master.try_clone()?;
    let slave_fd = opened.slave_fd;

    let mut cmd = command(req);
    apply_session_args_and_env(&mut cmd, req);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid/ioctl/dup2/close below are all async-signal-safe and
    // operate only on fds already owned by this (freshly forked,
    // single-threaded) child. Making the child a session leader and
    // handing it the slave as its controlling terminal is exactly what a
    // terminal emulator does for any interactive shell.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::dup2(slave_fd, 0) < 0
                || libc::dup2(slave_fd, 1) < 0
                || libc::dup2(slave_fd, 2) < 0
            {
                return Err(io::Error::last_os_error());
            }
            if slave_fd > 2 {
                libc::close(slave_fd);
            }
            reset_forwarded_signal_dispositions();
            Ok(())
        });
    }

    let spawn_result = cmd.spawn();
    // The parent's copy of the slave fd is never needed again: the child
    // has its own dup2'd copies on 0/1/2 (or spawning failed entirely).
    unsafe {
        libc::close(slave_fd);
    }
    let child = spawn_result.map_err(|e| spawn_failure(e, req, "spawning on a pty"))?;
    let pgid = child.id() as libc::pid_t;

    Ok(SpawnedSession {
        child,
        pgid,
        stdin: Some(Box::new(opened.master) as Box<dyn Write + Send>),
        stdout: Box::new(stdout_handle) as Box<dyn Read + Send>,
        stderr: None,
        resize_handle: Some(resize_handle),
    })
}

#[cfg(test)]
mod tests {

    /// `ENOENT` names which input was missing: a program not on `PATH` read
    /// as a missing directory before.
    #[test]
    fn an_overlay_that_unsets_the_redirect_does_not_take_it_from_sessions() {
        let insert = crate::runtime::redirect::INSERT_VAR;
        let mut cmd = Command::new("true");
        let overlay = EnvOverlay {
            set: Default::default(),
            unset: vec![insert.to_owned()],
        };
        apply_overlay(&mut cmd, Some(&overlay), |own| {
            assert_eq!(own, None, "what activation unset is not resurrected");
            vec![(insert, "/l".into())]
        });
        let got = cmd.get_envs().find(|(k, _)| *k == insert).unwrap().1;
        assert_eq!(got, Some(std::ffi::OsStr::new("/l")));
    }

    /// `add-claude-agent-recipe` 1.3: each `temp_env` name gets the
    /// session's `TMPDIR`, after `env`, so a request can't point it elsewhere
    /// by also setting it; with no `temp_env`, nothing is added.
    #[test]
    fn temp_env_names_take_the_sessions_tmpdir() {
        let req = |env: &[(&str, &str)], temp_env: &[&str]| SpawnRequest {
            cmd: "true".into(),
            args: Vec::new(),
            cwd: "/".into(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            unset_env: Vec::new(),
            temp_env: temp_env.iter().map(|v| v.to_string()).collect(),
            pty: None,
        };
        let env_of = |req: &SpawnRequest| {
            let mut cmd = Command::new("true");
            apply_session_args_and_env(&mut cmd, req);
            cmd.get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let set = env_of(&req(
            &[("TMPDIR", "/private/tmp/dc-1/abc"), ("AGENT_TMP", "/tmp")],
            &["AGENT_TMP", "OTHER_TMP"],
        ));
        assert_eq!(set["AGENT_TMP"].as_deref(), Some("/private/tmp/dc-1/abc"));
        assert_eq!(set["OTHER_TMP"].as_deref(), Some("/private/tmp/dc-1/abc"));
        let none = env_of(&req(&[("TMPDIR", "/x")], &[]));
        assert!(!none.contains_key("AGENT_TMP"), "{none:?}");
    }

    #[test]
    fn a_missing_program_and_a_missing_directory_are_told_apart() {
        let req = |cmd: &str, cwd: &str| SpawnRequest {
            cmd: cmd.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            env: Default::default(),
            unset_env: Vec::new(),
            temp_env: Vec::new(),
            pty: None,
        };
        let program = spawn(&req("devcroft-no-such-program", "/")).err().unwrap();
        assert!(
            program
                .to_string()
                .contains("not found on the sandbox's PATH"),
            "{program}"
        );
        let dir = spawn(&req("/bin/sh", "/devcroft/no/such/dir"))
            .err()
            .unwrap();
        assert!(dir.to_string().contains("working directory"), "{dir}");
    }

    use super::*;
    use std::collections::BTreeMap;

    fn req(cmd: &str, args: &[&str], pty: Option<PtySize>) -> SpawnRequest {
        SpawnRequest {
            cmd: cmd.to_string(),
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd: "/".to_string(),
            env: BTreeMap::new(),
            unset_env: Vec::new(),
            temp_env: Vec::new(),
            pty,
        }
    }

    #[test]
    fn piped_session_echoes_stdin_to_stdout_and_exits_cleanly() {
        let mut session = spawn(&req("cat", &[], None)).unwrap();
        session.stdin.take().unwrap().write_all(b"hello\n").unwrap();
        // stdin was owned by a Box that's now dropped, closing the pipe so
        // `cat` sees EOF and exits.

        let mut out = Vec::new();
        session.stdout.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"hello\n");

        let status = session.child.wait().unwrap();
        assert_eq!(status.code(), Some(0));
    }

    #[test]
    fn piped_session_is_its_own_process_group() {
        let session = spawn(&req("sh", &["-c", "echo $$"], None)).unwrap();
        // setpgid(0,0) makes the child its own group leader, so pgid == pid.
        assert_eq!(session.pgid, session.child.id() as libc::pid_t);
    }

    #[test]
    fn pty_session_produces_output_over_the_master() {
        let mut session = spawn(&req(
            "sh",
            &["-c", "echo hello-pty"],
            Some(PtySize { rows: 24, cols: 80 }),
        ))
        .unwrap();
        assert!(session.resize_handle.is_some());

        let out = read_until_closed(&mut session.stdout);
        assert!(
            String::from_utf8_lossy(&out).contains("hello-pty"),
            "expected pty output to contain the echoed text, got {out:?}"
        );
    }

    /// Once a pty's last slave closes, Linux/BSD return `EIO` on further
    /// master reads instead of a clean `Ok(0)` — connection.rs's `pump`
    /// treats that the same as EOF; tests need the same tolerance or a
    /// process that exits before the buffer drains loses data to
    /// `read_to_end`'s default "discard on error" behavior.
    fn read_until_closed(r: &mut dyn Read) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) => panic!("unexpected read error: {e}"),
            }
        }
        out
    }
}
