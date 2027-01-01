//! `down` and `rm` (task 4.2): stop a sandbox's keeper, optionally
//! removing its state entirely. Both terminate the same way — SIGTERM,
//! escalating to SIGKILL after a grace period — the lifecycle spec's
//! teardown requirement names explicitly.

use std::fmt;
use std::io;
use std::path::Path;
use std::time::Duration;

use super::state::{self, StatePaths};

/// Longer than the keeper's own inner per-session grace period
/// (`keeper::connection::DEFAULT_GRACE_PERIOD`, 2s): the keeper's SIGTERM
/// handler drains its sessions gracefully before exiting, and that needs
/// room to finish before this supervisor-level grace period gives up and
/// escalates to SIGKILL against the keeper process itself.
pub const GRACE_PERIOD: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum TerminateError {
    State(io::Error),
}

impl From<io::Error> for TerminateError {
    fn from(e: io::Error) -> Self {
        TerminateError::State(e)
    }
}

impl fmt::Display for TerminateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TerminateError::State(e) => write!(f, "state: {e}"),
        }
    }
}

impl std::error::Error for TerminateError {}

/// Stops the keeper but keeps state and the compiled policy — a
/// subsequent `up` reuses them.
pub fn down(sandbox_name: &str) -> Result<(), TerminateError> {
    down_at(&StatePaths::new(sandbox_name)?)
}

/// Stops the keeper and removes all state for the sandbox — including
/// the service artifacts, which are the one part that does not live in
/// the state dir.
///
/// They cannot: `process-compose` has to read its config and bind its
/// socket from inside the sandbox, and the state dir is baseline-denied
/// there (`services::ARTIFACT_DIR`). So they sit in the project root,
/// and `rm` is the only thing that can clean them up. Scoped to exactly
/// `<root>/.devcroft/<name>/` — never the shared `.devcroft/` parent,
/// which may hold another sandbox's artifacts.
pub fn rm(sandbox_name: &str) -> Result<(), TerminateError> {
    let paths = StatePaths::new(sandbox_name)?;
    rm_at(&paths, sandbox_name)?;
    // After the lifecycle lock is released: each sweep takes its store's
    // lock exclusively, so no `up` sits between acquiring an object and
    // recording it, and this sandbox's `Meta` is already gone.
    for provider in crate::provider::artifacts::STORE_PROVIDERS {
        crate::provider::artifacts::sweep(provider).map_err(|e| io::Error::other(e.to_string()))?;
    }
    Ok(())
}

/// The project root's artifacts for `sandbox_name`, and the shared derived
/// environments once nothing else remains. Called with the lifecycle lock
/// held, so a concurrent `up` of the same sandbox cannot recreate them in
/// between and lose them (`validate-before-recreate`).
fn remove_project_artifacts(root: &str, sandbox_name: &str) -> Result<(), TerminateError> {
    let artifacts = crate::services::artifact_dir(Path::new(root), sandbox_name);
    match std::fs::remove_dir_all(&artifacts) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    // The project's hook-free flox environments (`sandbox-provisioning`
    // P2d) are **shared** between sandboxes on one project root, and their
    // links keep the closure a running sandbox uses from being
    // garbage-collected. So they go only with the last sandbox: when no
    // directory is left here but copies an older version kept. Plain files
    // (`checkout-id`, `.gitignore`) belong to the checkout, not a sandbox.
    let shared = Path::new(root).join(crate::services::ARTIFACT_DIR);
    let remaining: Vec<_> = std::fs::read_dir(&shared)
        .map(|entries| entries.filter_map(Result::ok).collect())
        .unwrap_or_default();
    let is_old_copy = |e: &std::fs::DirEntry| {
        e.file_name()
            .to_string_lossy()
            .starts_with(crate::provider::DERIVED_ENV_PREFIX)
    };
    let is_dir = |e: &std::fs::DirEntry| e.file_type().is_ok_and(|t| t.is_dir());
    if remaining.iter().all(|e| is_old_copy(e) || !is_dir(e)) {
        for entry in remaining.iter().filter(|e| is_old_copy(e)) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
        crate::provider::flox::remove_private_envs(Path::new(root));
    }
    // Best-effort: succeeds only while empty, so the last sandbox
    // out takes the shared parent with it and any other sandbox's
    // artifacts keep it alive.
    let _ = std::fs::remove_dir(shared);
    Ok(())
}

// Split from `down`/`rm` so tests can drive a `StatePaths` pointed at a
// scratch dir directly, rather than mutating the process-wide `HOME` env
// var to redirect `StatePaths::new` — which previously raced every other
// test in the binary that shells out (e.g. `policy::why`'s `nono why`
// subprocess, which inherits whatever `HOME` happened to be set to at
// that instant).
fn down_at(paths: &StatePaths) -> Result<(), TerminateError> {
    // Same lock `up` holds for its own critical section — serializes
    // this against a concurrent `up` for the same sandbox, not only
    // `up` against itself. See `acquire_lifecycle_lock`'s doc.
    let lock = state::acquire_lifecycle_lock(&paths.lifecycle_lock)?;
    stop_if_running(paths)?;
    crate::runtime::local_temp::clean(&paths.root, false)?;
    state::clear_runtime_state(paths)?;
    // `down` on a name with no state at all: nothing will use the lock.
    if !paths.root.exists() {
        lock.remove();
    }
    Ok(())
}

fn rm_at(paths: &StatePaths, sandbox_name: &str) -> Result<(), TerminateError> {
    let lock = state::acquire_lifecycle_lock(&paths.lifecycle_lock)?;
    // Read under the lock, before the state dir goes away: `meta.json` is
    // the only record of which project root this sandbox belongs to, and a
    // concurrent `up` cannot rewrite it while the lock is held.
    let meta = state::read_meta(&paths.meta).ok().flatten();
    let brew_prefix = meta.as_ref().and_then(|m| m.brew_prefix.clone());
    let project_root = meta.map(|meta| meta.project_root);
    stop_if_running(paths)?;
    crate::runtime::local_temp::clean(&paths.root, true)?;
    match std::fs::remove_dir_all(&paths.root) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if let (Some(prefix), Some(root)) = (&brew_prefix, &project_root) {
        remove_brew_prefix(Path::new(prefix), Path::new(root), sandbox_name)?;
    }
    if let Some(root) = project_root {
        remove_project_artifacts(&root, sandbox_name)?;
    }
    // Last, still held: the lock lives outside `root`, in the shared data
    // dir, so removing `root` never touched it.
    lock.remove();
    Ok(())
}

/// The sandbox's brew prefix (`crate::brew_prefix`), deleted only when its
/// owner file still names this sandbox. Otherwise it's left alone and
/// reported: a prefix another sandbox has since claimed is not this one's to
/// delete (`add-brew-package-layer`).
fn remove_brew_prefix(
    prefix: &Path,
    project_root: &Path,
    sandbox_name: &str,
) -> Result<(), TerminateError> {
    if !prefix.exists() {
        return Ok(());
    }
    if crate::brew_prefix::owned_by(prefix, project_root, sandbox_name) {
        crate::brew_prefix::remove(prefix)?;
    } else {
        eprintln!(
            "devcroft: brew prefix {} was left in place: its owner file does not name sandbox '{sandbox_name}'",
            prefix.display()
        );
    }
    Ok(())
}

fn stop_if_running(paths: &StatePaths) -> io::Result<()> {
    // `terminate_and_wait` reads and identity-verifies each pidfile
    // itself (`state::is_same_process` — see its doc for the reuse race
    // this closes) and no-ops if either is absent or stale, so no
    // separate `health()`/liveness check is needed first.
    state::terminate_and_wait(&paths.pidfile, GRACE_PERIOD);
    // The egress proxy (add-egress-proxy) is a separate process from the
    // keeper — see `crate::proxy`'s module doc — so tearing down the
    // keeper above says nothing about it. It has no control socket to
    // probe health through the way the keeper does; its pidfile alone is
    // the only record of it.
    state::terminate_and_wait(&paths.proxy_pidfile, GRACE_PERIOD);
    // A process that left its session's process group (a daemon that
    // called `setsid`) outlives the keeper where there is no PID namespace
    // to end it; `stray` finds it by the mark the keeper's environment
    // carried.
    super::stray::stop(&paths.root, GRACE_PERIOD);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn rm_deletes_only_its_own_brew_prefix() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("dc-rm-brew-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let project = Path::new("/proj");
        let a = crate::brew_prefix::prepare(&root, project, "a").unwrap();
        let b = crate::brew_prefix::prepare(&root, project, "b").unwrap();
        std::fs::create_dir_all(a.join("bin")).unwrap();
        std::fs::create_dir_all(b.join("bin")).unwrap();

        remove_brew_prefix(&a, project, "a").unwrap();
        assert!(!a.exists());
        assert!(b.join("bin").exists());

        // A prefix whose owner file names another sandbox is left alone.
        remove_brew_prefix(&b, project, "a").unwrap();
        assert!(b.join("bin").exists());

        // Already gone: nothing to do.
        remove_brew_prefix(&a, project, "a").unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }
    use std::path::PathBuf;

    /// Short and hash-based, not `name` verbatim — see the identical
    /// comment on `state::tests::tempdir`, which this mirrors: a unix
    /// socket path has a low, OS-enforced length ceiling (macOS's
    /// `SUN_LEN` is 104 bytes) that a descriptive name plus a deep host
    /// `TMPDIR` can overflow.
    fn tempdir(name: &str) -> StatePaths {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        name.hash(&mut hasher);
        let root = std::env::temp_dir().join(format!(
            "dctm-{:08x}-{}",
            hasher.finish() as u32,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        StatePaths::in_dir(root)
    }

    #[test]
    fn down_is_a_no_op_when_nothing_is_running() {
        down_at(&tempdir("down-noop")).unwrap();
    }

    #[test]
    fn rm_removes_state_dir_even_when_nothing_is_running() {
        let paths = tempdir("rm-noop");
        std::fs::write(&paths.profile, "{}").unwrap();

        rm_at(&paths, "t").unwrap();

        assert!(!paths.root.exists());
    }

    /// `rm` removes the sandbox's `<name>.lock`, which `StatePaths::new`
    /// puts beside its root, not inside it, so deleting the root never
    /// touched it: every removed sandbox used to leave one behind.
    #[test]
    fn rm_removes_the_lock_that_lives_beside_the_root() {
        let mut paths = tempdir("rm-lock");
        paths.lifecycle_lock = paths.root.with_extension("lock");
        std::fs::write(&paths.profile, "{}").unwrap();

        rm_at(&paths, "t").unwrap();

        assert!(!paths.root.exists());
        assert!(!paths.lifecycle_lock.exists(), "rm left the lock file");
    }

    #[test]
    fn down_terminates_a_live_keeper_and_keeps_state() {
        let paths = tempdir("down-live");
        std::fs::write(&paths.profile, "{}").unwrap();
        let _listener = UnixListener::bind(&paths.socket).unwrap();

        let mut child = std::process::Command::new("sleep")
            .arg("100")
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        state::write_pidfile(&paths.pidfile, pid).unwrap();
        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });

        down_at(&paths).unwrap();
        reaper.join().unwrap();

        assert!(!state::is_process_alive(pid));
        assert!(!paths.pidfile.exists());
        assert!(!paths.socket.exists());
        assert!(paths.profile.exists(), "down must keep compiled policy");
    }

    #[test]
    fn rm_terminates_a_live_keeper_and_removes_all_state() {
        let paths = tempdir("rm-live");
        std::fs::write(&paths.profile, "{}").unwrap();
        let _listener = UnixListener::bind(&paths.socket).unwrap();

        let mut child = std::process::Command::new("sleep")
            .arg("100")
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        state::write_pidfile(&paths.pidfile, pid).unwrap();
        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });

        let root: PathBuf = paths.root.clone();
        rm_at(&paths, "t").unwrap();
        reaper.join().unwrap();

        assert!(!state::is_process_alive(pid));
        assert!(!root.exists());
    }
}
