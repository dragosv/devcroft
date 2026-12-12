//! Processes a sandbox started that left its keeper's process tree
//! (`add-mvp-core` lifecycle, "Teardown"): a daemon that calls `setsid`
//! and is reparented to `launchd` is no longer in any session's process
//! group, so the keeper's `kill(-pgid, …)` misses it and it outlives
//! `down`. Measured with opencode 2.5.1, whose `opencode service start`
//! leaves `opencode serve --service` running after `down` and
//! `up --recreate` on macOS.
//!
//! On Linux the keeper is PID 1 of the sandbox's own PID namespace where
//! the host allows one, and the kernel ends every process in it when the
//! keeper exits. macOS has no PID namespace and no subreaper, so the
//! keeper puts [`MARK_VAR`] in its own environment, every process the
//! sandbox starts inherits it, and `down`, `rm`, `up --recreate` and
//! stale-keeper recovery look for it in the initial environment of each
//! of the user's processes (`sysctl(KERN_PROCARGS2)`) once the keeper has
//! stopped.
//!
//! What it can't find: a process that re-executed itself with an
//! environment without the mark, and a SIP-protected binary, whose
//! arguments and environment the kernel withholds. Accident protection,
//! not a boundary (`docs/known-gaps.md`).

use std::path::Path;
use std::time::Duration;

/// Set in the keeper's environment, so in every process a session, hook
/// or service starts. Not secret: it names a sandbox, it grants nothing.
pub const MARK_VAR: &str = "DEVCROFT_SANDBOX_ID";

/// The mark's value for the sandbox whose state directory is `root`: the
/// first 16 bytes of its path's SHA-256, in hex. Unique per sandbox on a
/// host, the same across that sandbox's `up`s, so a process an earlier
/// keeper left behind is found too.
pub fn mark(root: &Path) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(root.as_os_str().as_encoded_bytes());
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `env`, a process's environment as `KEY=value` entries, carries
/// `entry` (`MARK_VAR=<mark>`) exactly: a value that merely starts with
/// the mark is another sandbox's.
fn carries(env: &[&[u8]], entry: &[u8]) -> bool {
    env.contains(&entry)
}

/// The environment entries of a `KERN_PROCARGS2` buffer: `argc` (a native
/// `int`), the executable path, NUL padding, `argc` arguments, then the
/// environment up to the first empty string. `None` for a buffer that
/// doesn't have that shape.
fn procargs_env(buf: &[u8]) -> Option<Vec<&[u8]>> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
    let mut rest = &buf[4..];
    // The executable path, then the padding after it.
    let end = rest.iter().position(|&b| b == 0)?;
    rest = &rest[end..];
    let start = rest.iter().position(|&b| b != 0)?;
    rest = &rest[start..];
    let mut strings = rest.split(|&b| b == 0);
    for _ in 0..argc {
        strings.next()?;
    }
    Some(strings.take_while(|s| !s.is_empty()).collect())
}

/// Ends every process of the user's that carries this sandbox's mark:
/// SIGTERM, then SIGKILL to whatever is still the same process after
/// `grace`. Call it once the keeper is down, never while it runs: a
/// running keeper's sessions carry the mark too. Returns how many it
/// signaled.
#[cfg(target_os = "macos")]
pub fn stop(root: &Path, grace: Duration) -> usize {
    let entry = format!("{MARK_VAR}={}", mark(root));
    let found: Vec<(libc::pid_t, u64)> = macos::user_pids()
        .into_iter()
        .filter(|&pid| pid != std::process::id() as libc::pid_t)
        .filter_map(|pid| {
            let start = macos::start_time(pid)?;
            let buf = macos::procargs(pid)?;
            carries(&procargs_env(&buf)?, entry.as_bytes()).then_some((pid, start))
        })
        .collect();
    for &(pid, start) in &found {
        if macos::start_time(pid) == Some(start) {
            // SAFETY: a pid whose start time was just checked again.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
    let deadline = std::time::Instant::now() + grace;
    let alive = |&(pid, start): &(libc::pid_t, u64)| macos::start_time(pid) == Some(start);
    while std::time::Instant::now() < deadline && found.iter().any(alive) {
        std::thread::sleep(Duration::from_millis(50));
    }
    for item in found.iter().filter(|p| alive(p)) {
        // SAFETY: as above.
        unsafe { libc::kill(item.0, libc::SIGKILL) };
    }
    found.len()
}

/// Elsewhere the PID namespace ends them, or nothing here can find them
/// (`docs/known-gaps.md`).
#[cfg(not(target_os = "macos"))]
pub fn stop(_root: &Path, _grace: Duration) -> usize {
    0
}

#[cfg(target_os = "macos")]
mod macos {
    /// Every pid the kernel lists that belongs to this user.
    pub fn user_pids() -> Vec<libc::pid_t> {
        // SAFETY: a null buffer asks only for the count.
        let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if n <= 0 {
            return Vec::new();
        }
        // Room for processes started between the two calls.
        let mut pids = vec![0 as libc::pid_t; n as usize + 64];
        let bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
        // SAFETY: `pids` is writable for `bytes` bytes.
        let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        pids.truncate(n.max(0) as usize);
        // SAFETY: a plain getter.
        let uid = unsafe { libc::getuid() };
        pids.retain(|&pid| pid > 0 && bsdinfo(pid).is_some_and(|i| i.pbi_uid == uid));
        pids
    }

    fn bsdinfo(pid: libc::pid_t) -> Option<libc::proc_bsdinfo> {
        // SAFETY: zeroed is a valid `proc_bsdinfo`.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: `info` is a valid, writable `proc_bsdinfo` of `size` bytes.
        let n = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        (n == size && info.pbi_status != libc::SZOMB).then_some(info)
    }

    /// When `pid` started, in microseconds: with the pid, what tells this
    /// process from a later one given the same number.
    pub fn start_time(pid: libc::pid_t) -> Option<u64> {
        bsdinfo(pid).map(|i| i.pbi_start_tvsec * 1_000_000 + i.pbi_start_tvusec)
    }

    /// `pid`'s `KERN_PROCARGS2` buffer: its arguments and the environment
    /// it was executed with.
    pub fn procargs(pid: libc::pid_t) -> Option<Vec<u8>> {
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        let mut argmax: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        // SAFETY: `argmax` is writable for `len` bytes.
        let r = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                (&raw mut argmax).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if r != 0 || argmax <= 0 {
            return None;
        }
        let mut buf = vec![0u8; argmax as usize];
        let mut len = buf.len();
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        // SAFETY: `buf` is writable for `len` bytes.
        let r = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if r != 0 {
            return None;
        }
        buf.truncate(len);
        Some(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn procargs(args: &[&str], env: &[&str]) -> Vec<u8> {
        let mut buf = (args.len() as i32).to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/bin/exe\0\0\0\0");
        for s in args.iter().chain(env) {
            buf.extend_from_slice(s.as_bytes());
            buf.push(0);
        }
        buf.extend_from_slice(b"\0trailing\0");
        buf
    }

    #[test]
    fn the_environment_follows_the_arguments() {
        let buf = procargs(&["exe", "A=1"], &["HOME=/h", "DEVCROFT_SANDBOX_ID=ab"]);
        let env = procargs_env(&buf).unwrap();
        // `A=1` is an argument, not an environment entry.
        assert_eq!(env, vec![&b"HOME=/h"[..], b"DEVCROFT_SANDBOX_ID=ab"]);
        assert!(carries(&env, b"DEVCROFT_SANDBOX_ID=ab"));
        assert!(!carries(&env, b"DEVCROFT_SANDBOX_ID=a"));
        assert!(procargs_env(&[1, 0]).is_none());
    }

    #[test]
    fn the_mark_is_per_state_directory() {
        let a = mark(Path::new("/data/devcroft/a"));
        assert_eq!(a.len(), 32);
        assert_eq!(a, mark(Path::new("/data/devcroft/a")));
        assert_ne!(a, mark(Path::new("/data/devcroft/ab")));
    }

    /// A process outside any session, carrying the mark, is ended; one
    /// with another sandbox's mark is not. The children are this test
    /// binary, running [`a_marked_child_waits`]: `/bin/sleep` is
    /// SIP-protected, the kernel withholds its environment, and a copy of
    /// it outside `/bin` doesn't start (measured: stuck exiting).
    #[cfg(target_os = "macos")]
    #[test]
    fn stop_ends_only_the_marked_processes() {
        use std::os::unix::process::ExitStatusExt;
        let root =
            Path::new("/nonexistent/devcroft-stray-test").join(std::process::id().to_string());
        let other = root.join("other");
        let run = |r: &Path| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "lifecycle::stray::tests::a_marked_child_waits"])
                .args(["--ignored", "--nocapture"])
                .env(MARK_VAR, mark(r))
                .env(CHILD_VAR, "1")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };
        let mut marked = run(&root);
        let mut unmarked = run(&other);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(stop(&root, Duration::from_secs(2)), 1);
        assert_eq!(marked.wait().unwrap().signal(), Some(libc::SIGTERM));
        assert!(unmarked.try_wait().unwrap().is_none());
        unmarked.kill().unwrap();
        unmarked.wait().unwrap();
    }

    #[cfg(target_os = "macos")]
    const CHILD_VAR: &str = "DEVCROFT_STRAY_TEST_CHILD";

    /// The child [`stop_ends_only_the_marked_processes`] spawns; does
    /// nothing when run on its own.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "spawned by stop_ends_only_the_marked_processes"]
    fn a_marked_child_waits() {
        if std::env::var_os(CHILD_VAR).is_some() {
            std::thread::sleep(Duration::from_secs(30));
        }
    }
}
