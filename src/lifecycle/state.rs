//! State-dir layout and pid/health bookkeeping for one sandbox (task 4.2).
//! Everything here is pure filesystem/process bookkeeping — `up.rs` is
//! where it gets composed into the actual supervisor sequence.

use serde::{Deserialize, Serialize};
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Where one sandbox's runtime state lives. Mirrors the layout CLAUDE.md
/// and design.md already document as `<state>/<name>/...`.
pub struct StatePaths {
    pub root: PathBuf,
    pub socket: PathBuf,
    pub pidfile: PathBuf,
    pub profile: PathBuf,
    pub log: PathBuf,
    pub meta: PathBuf,
    /// The ssh spec's embedded server socket: mode 0600, inside this
    /// (mode 0700 — see [`Self::new`]) state dir. Bound host-side and fd-
    /// inherited by the keeper, same as `socket` above — never read back
    /// off disk by the keeper itself.
    pub ssh_socket: PathBuf,
    /// The ssh spec's per-sandbox *ephemeral* host key: regenerated every
    /// `up`, never reused across them. Written here for at-rest storage,
    /// but — like every other file in this baseline-denied tree (see
    /// `policy::DEVCROFT_DATA_DIR`) — the keeper cannot read it back
    /// either; `up` passes the key material down directly instead (see
    /// `ssh::keys` and `up.rs`).
    pub ssh_host_key: PathBuf,
    /// The egress proxy's own pidfile (add-egress-proxy) — separate from
    /// `pidfile` because the proxy is a separate process from the keeper,
    /// spawned only when `CompiledPolicy::wants_egress_proxy()` is true,
    /// and torn down independently: it is never restricted by (and so
    /// never shares fate with) the keeper's own `apply_auto` call.
    pub proxy_pidfile: PathBuf,
    /// The egress proxy's own log — separate from `log`, which is the
    /// keeper's (and hooks', per its own `O_APPEND`/single-write
    /// discipline). Kept apart rather than shared because the two are
    /// independent processes with independent lifetimes; nothing currently
    /// requires interleaving their records in one file the way hook
    /// output and keeper spawn/exit records must interleave.
    pub proxy_log: PathBuf,
    /// The egress proxy's *unix* listener, alongside its TCP one.
    ///
    /// Exists because a pathname unix socket crosses a **network
    /// namespace** while a TCP loopback listener does not. A sandbox
    /// isolated by `CompiledPolicy::wants_network_isolation` has its own
    /// port table and no route to the host's loopback, so this is the
    /// only way it can reach a proxy that must stay outside its
    /// namespace to have real network access. Measured before being
    /// built on (`tests/unix_socket_not_mediated.rs`): the same property
    /// also means Landlock does not mediate reaching it, which is a
    /// documented gap in its own right — see `docs/known-gaps.md`.
    ///
    /// Short by construction. `sun_path` is 108 bytes and this lives
    /// under the state dir, not the project root, so a deeply nested
    /// project cannot push it over — the failure mode being avoided is
    /// the one `UpError::Config` already names for service supervisor
    /// sockets.
    pub proxy_socket: PathBuf,
    /// An `flock(2)` mutex serializing `up`/`down`/`rm` for this one
    /// sandbox — see `acquire_lifecycle_lock`'s doc for why it exists
    /// and what it closes. Never removed by `clear_runtime_state`, `rm`'s
    /// directory removal included: an open, already-locked fd stays
    /// valid after its directory entry is unlinked (POSIX `flock` binds
    /// to the open file description, not the path), so a concurrent
    /// waiter already blocked on it is unaffected, and the next `up`
    /// simply recreates the path fresh via `O_CREAT`, acquiring an
    /// unrelated, unclaimed lock.
    pub lifecycle_lock: PathBuf,
    /// `add-mount-isolation`'s pivot target — an empty directory `up`
    /// creates before spawning the keeper, which `fleet::mount::
    /// construct_view` mounts a `tmpfs` onto and `pivot_root`s into,
    /// inside the keeper's own private mount namespace. Never has
    /// meaningful content from the *host*'s point of view: every mount
    /// `construct_view` makes stays confined to that namespace (private
    /// propagation, design.md M1), so this directory looks empty on the
    /// host for as long as the keeper runs and needs only an ordinary
    /// `remove_dir_all` at teardown — no unmount, since the host's own
    /// mount table was never touched.
    pub mount_root: PathBuf,
}

impl StatePaths {
    /// The single choke point every caller reaches a state directory
    /// through — which is exactly why the name is validated *here*
    /// rather than trusted to each caller. Before this check, a raw,
    /// unvalidated string reached this join from several independent
    /// places (`cli_exec`/`cli_shell`'s own explicit-name parsing,
    /// `ssh::proxy::sandbox_name_from_host`'s SSH-hostname extraction),
    /// and a value like `../../target` survived the join to make
    /// `rm`/`down` operate outside the state root entirely — confirmed
    /// live by actually deleting a scratch directory with it. The config
    /// spec's "Name constraints" requirement was already written to cover
    /// exactly this ("every other source of a sandbox name... SHALL be
    /// held to the identical constraint"); this is where it was missing.
    ///
    /// Returns `io::ErrorKind::InvalidInput` for an invalid name — a
    /// distinct kind from filesystem/permission failures, so a caller
    /// that wants a precise "not a valid sandbox name" message (rather
    /// than devcroft's generic "state" error layer) can match on it, the
    /// way `resolve_name_arg` does before this is ever called at all, for
    /// the two commands (`down`, `rm`) most directly implicated by the
    /// traversal above.
    pub fn new(sandbox_name: &str) -> io::Result<Self> {
        if !crate::config::is_valid_name(sandbox_name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "'{sandbox_name}' is not a valid sandbox name \
                     ([a-z0-9][a-z0-9-]{{0,31}})"
                ),
            ));
        }
        let dir = data_dir()?;
        let mut paths = Self::in_dir(dir.join(sandbox_name));
        // Deliberately *not* `root.join("lifecycle.lock")` here (unlike
        // `in_dir`'s fallback below): `up` must acquire this lock before
        // it knows whether it will ever need `root` to exist at all — a
        // provider resolution failure leaves `root` never created on
        // purpose (see `up.rs`'s own comment on that; found by an earlier
        // review after this repo's own state dir accumulated 23 empty
        // leftover sandbox directories from failed `up`s). Putting the
        // lock one level up, in the shared data dir all sandboxes already
        // live under, means acquiring it never has to create — or risk
        // leaving behind — a per-sandbox directory that whole prior fix
        // exists to avoid. `ps`'s own directory scan already skips
        // non-directory entries, so a `<name>.lock` file here is inert to
        // it regardless. Being outside `root` also means deleting `root`
        // never removes it: `rm`, and an `up` or `down` that ends with no
        // `root`, remove it explicitly (`LifecycleLock::remove`).
        paths.lifecycle_lock = dir.join(format!("{sandbox_name}.lock"));
        Ok(paths)
    }

    /// Builds every path under a given root. `new` is the production
    /// entrypoint (root derived from `$HOME`); tests use this directly to
    /// point at a scratch dir without needing a struct literal repeated
    /// per file or touching the real `HOME`-derived data dir.
    pub fn in_dir(root: PathBuf) -> Self {
        StatePaths {
            socket: root.join("control.sock"),
            pidfile: root.join("keeper.pid"),
            profile: root.join("profile.json"),
            log: root.join("keeper.log"),
            meta: root.join("meta.json"),
            ssh_socket: root.join("ssh.sock"),
            ssh_host_key: root.join("ssh_host_ed25519_key"),
            proxy_pidfile: root.join("proxy.pid"),
            proxy_log: root.join("proxy.log"),
            proxy_socket: root.join("proxy.sock"),
            // Inside `root` here (unlike `new`'s override above) because
            // every test that calls `in_dir` directly already creates
            // `root` itself before doing anything else with it — there is
            // no "don't create the directory yet" concern to preserve for
            // a caller that made the directory before this function ever
            // ran.
            lifecycle_lock: root.join("lifecycle.lock"),
            mount_root: root.join("mount-root"),
            root,
        }
    }
}

/// Held for `up`/`down`/`rm`'s entire critical section — see
/// `acquire_lifecycle_lock`. Never read; its only job is to keep the
/// fd open (and so the `flock` held) until this is dropped, at which
/// point the kernel releases it as a side effect of the fd closing.
pub struct LifecycleLock {
    // Never read: held only so the fd, and with it the `flock`, lives
    // until this is dropped.
    _file: std::fs::File,
    path: PathBuf,
}

impl LifecycleLock {
    /// Unlink the lock file, then release it: for a sandbox that no longer
    /// has any state (`rm`, or an `up` that failed before creating its
    /// directory). Without this every sandbox ever named left a
    /// `<name>.lock` in the shared data dir for good, since the file lives
    /// outside the per-sandbox root that `rm` deletes (measured: 1646 of
    /// them on one development machine).
    ///
    /// Safe against a process already blocked on the same file only
    /// because [`acquire_lifecycle_lock`] re-checks, after its `flock`,
    /// that the path still names the inode it locked: that waiter wakes
    /// holding a lock on an unlinked inode, sees the mismatch, and retries
    /// on whatever file now exists, so it never holds the lock alongside a
    /// newcomer that created a fresh file.
    pub fn remove(self) {
        // Best-effort: a leftover lock file is litter, not a failure.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Serializes every lifecycle operation on one sandbox against every
/// other. Before this existed, two concurrent `up` invocations for the
/// same (not-yet-running) sandbox could both observe `Health::None`, both
/// resolve the provider and compile the policy, and both bind the control
/// socket and spawn a keeper — the second `write_pidfile` silently
/// overwrites the first's record, orphaning that first keeper's listener
/// and any sessions it already accepted, with nothing left on disk
/// pointing at it for a later `down`/`rm` to find. Found by adversarial
/// review.
///
/// `flock(2)`, not a lockfile-with-a-pid convention: the kernel releases
/// an `flock` automatically when the holding process's file descriptor
/// table is torn down for *any* reason — clean exit, panic, `SIGKILL` —
/// so a process that dies while holding this can never leave a
/// permanently stuck lock for a later invocation to wait on forever, the
/// way a hand-rolled "does a lockfile exist" check would need its own
/// staleness logic to avoid. Blocks until acquired rather than failing
/// fast: two `up`s racing for the same sandbox should serialize, not
/// have the second one error out for a condition that resolves itself in
/// milliseconds.
pub fn acquire_lifecycle_lock(path: &Path) -> io::Result<LifecycleLock> {
    use std::os::fd::AsRawFd;
    // Idempotent, and needed on a genuinely fresh install: `path` lives
    // in the shared data dir (`StatePaths::new`'s doc explains why it's
    // not inside the per-sandbox root), which nothing may have created
    // yet the very first time any sandbox is ever brought up.
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // `truncate(false)`: this file's content is never read or meant to
    // carry anything — `flock` locks the inode, not any bytes in it — so
    // there is nothing to preserve, but nothing to gain by truncating
    // it either, and doing so is one more write to a file another
    // process might (harmlessly, but needlessly) be mid-`open` on.
    loop {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        // SAFETY: `file` owns a valid fd for the duration of this call, and
        // `flock` neither reads nor writes through it.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // The holder we waited on may have removed the file
        // (`LifecycleLock::remove`), in which case this lock is on an
        // inode nobody else will ever open: retry on the path as it is
        // now. A missing path is the same case.
        use std::os::unix::fs::MetadataExt;
        let locked = file.metadata()?;
        match std::fs::metadata(path) {
            Ok(now) if now.dev() == locked.dev() && now.ino() == locked.ino() => {
                return Ok(LifecycleLock {
                    _file: file,
                    path: path.to_path_buf(),
                });
            }
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Where the client ed25519 keypair lives (ssh spec's "Key management"
/// requirement): a sibling of every sandbox's own state dir, under the
/// same data dir, rather than inside any one of them — the same keypair
/// authenticates to every sandbox, so it isn't owned by one.
pub fn client_key_paths() -> io::Result<(PathBuf, PathBuf)> {
    let dir = data_dir()?;
    Ok((dir.join("id_ed25519"), dir.join("id_ed25519.pub")))
}

/// A fleet's state directory, for the sandbox name its manifest gives.
///
/// Under `_fleet` in the data dir: that name cannot be a sandbox name
/// (they start with `[a-z0-9]`), so a fleet can never collide with a
/// sandbox of the same name, and `ps` skips it for the same reason. Inside
/// devcroft's baseline-denied data dir, so no agent can read its own or
/// another agent's record or sockets' directory.
pub fn fleet_state_dir(sandbox_name: &str) -> io::Result<PathBuf> {
    if !crate::config::is_valid_name(sandbox_name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("'{sandbox_name}' is not a valid sandbox name ([a-z0-9][a-z0-9-]{{0,31}})"),
        ));
    }
    Ok(data_dir()?.join("_fleet").join(sandbox_name))
}

/// The `~/.local/share/devcroft` root all sandboxes live under.
/// `pub(super)` so `ps` (status.rs) can enumerate every sandbox directory
/// — the one thing that needs the root itself rather than one sandbox's
/// path under it.
/// Every port recorded by any sandbox on this host, running or not: what a
/// new allocation must avoid, so one sandbox does not take the port another
/// holds a record of while it is down.
pub fn recorded_allocations() -> io::Result<Vec<Allocation>> {
    let root = data_dir()?;
    let entries = match std::fs::read_dir(&root) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if let Ok(Some(meta)) = read_meta(&entry.path().join("meta.json")) {
            out.extend(meta.allocations);
        }
    }
    Ok(out)
}

pub(crate) fn recorded_artifact_objects() -> io::Result<std::collections::BTreeSet<String>> {
    let mut out = std::collections::BTreeSet::new();
    let root = data_dir()?;
    if !root.exists() {
        return Ok(out);
    }
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path().join("meta.json");
        if let Some(meta) = read_meta(&path)? {
            out.extend(meta.mise_object_id);
            out.extend(meta.pixi_object_id);
            out.extend(meta.runtime_object_id);
            out.extend(meta.agent_object_id);
            if let AgentMetaState::Selected(rec) = meta.agent_state {
                out.insert(rec.object_id);
            }
        }
    }
    Ok(out)
}

/// Lists every recorded sandbox `(sandbox_name, Meta)` under devcroft's state
/// root (`data_dir`), skipping `_fleet` and entries whose directory name is not
/// a valid sandbox name. Sorted by sandbox name for deterministic resolution.
pub fn list_recorded_sandboxes() -> io::Result<Vec<(String, Meta)>> {
    list_recorded_sandboxes_in(&data_dir()?)
}

/// Lists every recorded sandbox `(sandbox_name, Meta)` under an explicit state
/// root directory (used by tests and `list_recorded_sandboxes`).
pub fn list_recorded_sandboxes_in(root: &Path) -> io::Result<Vec<(String, Meta)>> {
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !crate::config::is_valid_name(&name) {
            continue;
        }
        if let Some(meta) = read_meta(&entry.path().join("meta.json"))? {
            out.push((name, meta));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

pub fn data_dir() -> io::Result<PathBuf> {
    let home = std::env::var("HOME")
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
    Ok(PathBuf::from(home).join(".local/share/devcroft"))
}

/// Protocol version supported by keepers started by this devcroft build
/// (2 = supports `SpawnRequest.unset_env`, `add-agent-packages` Task 3.2;
/// 3 = supports `SpawnRequest.temp_env`, `add-claude-agent-recipe` 1.3).
pub const KEEPER_PROTOCOL_VERSION: u32 = 3;

/// The oldest keeper protocol `agent run` accepts for a recipe: 3 when it
/// declares `requires.temp_env`, which an older keeper would ignore, and 2
/// otherwise, so a sandbox whose recipe doesn't need it isn't made to
/// recreate after an upgrade.
pub fn required_keeper_protocol(temp_env: &[String]) -> u32 {
    if temp_env.is_empty() { 2 } else { 3 }
}

/// Recorded at `up`, alongside the compiled profile: what `status`/`ps`
/// (task 4.3) need but can't ask the keeper for — the project root (the
/// keeper itself is never told its own state dir) and the environment
/// fingerprint from that `up`, for `provider::is_stale` to compare
/// against the environment's current fingerprint. `read_only_grants` is
/// what the provider resolved at that `up` (add-nix-provider task 3.4):
/// `policy --render`/`why` are otherwise pure functions of the manifest
/// alone and have no way to show a provider's store grants, since
/// resolving a provider means running it (`flox activate`/`nix develop`),
/// which those commands don't do. `#[serde(default)]` so `meta.json`
/// written before this field existed still deserializes, simply reporting
/// no grants until the next `up` records them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    /// Retains an immutable mise object while this sandbox is restartable.
    #[serde(default)]
    pub mise_object_id: Option<String>,
    /// Retains an immutable pixi object, the same way.
    #[serde(default)]
    pub pixi_object_id: Option<String>,
    pub project_root: String,
    pub env_fingerprint: String,
    #[serde(default)]
    pub read_only_grants: Vec<String>,
    /// The concrete backend the isolation tier resolved to at this `up`
    /// (`"process"` — the only value since `remove-gvisor-backend`) — recorded
    /// here for the same reason `env_fingerprint` is: `status` needs it
    /// and the keeper itself is never told its own state dir, so it
    /// can't answer either. `#[serde(default = "default_resolved_backend")]`
    /// so `meta.json` written before this field existed still
    /// deserializes: every sandbox that predates the hardened tier was,
    /// by definition, a `process`-tier one.
    #[serde(default = "default_resolved_backend")]
    pub resolved_backend: String,
    /// The service names the provider declared at this `up`.
    ///
    /// Recorded because it is the only thing that makes a *missing*
    /// service reportable. `status` learns live state by querying
    /// process-compose, which can only ever describe services it
    /// accepted — so a declared service the supervisor never took, or a
    /// supervisor that died before accepting any, showed up as an empty
    /// listing indistinguishable from a sandbox declaring no services.
    /// Reconciling the live answer against this list is what turns both
    /// into something `status` can name (`services::reconcile`).
    #[serde(default)]
    pub declared_services: Vec<String>,
    /// Whether resolving this environment executed a project-defined
    /// activation hook on the host, outside any sandbox
    /// (`fix-provisioning-hooks`).
    ///
    /// Recorded rather than only printed, for the same reason
    /// `resolved_backend` is: `up` reports it once, but `status` needs
    /// to answer the same question later without re-resolving, and the
    /// keeper cannot be asked. `#[serde(default)]` so a `meta.json`
    /// written before this field existed still deserializes, reading as
    /// "no hook" until the next `up` records the truth.
    #[serde(default)]
    pub ran_activation_hook: bool,
    /// Whether this `up` ran the provider's activation script in the
    /// provisioning process, confined (`sandbox-provisioning` task 30), so
    /// `up` can say what that reached rather than say nothing.
    #[serde(default)]
    pub activation_provisioned: bool,
    /// `post_create` was handed to the keeper and has not been seen to
    /// succeed. Set before the keeper starts, cleared once it answers, which
    /// it does only after its hooks ran. A recovery that finds it set runs
    /// `post_create` again: the create it belongs to never finished, so the
    /// "once, after the first successful `up`" rule has not been met. It used
    /// to be skipped, and the next `up` reported a healthy sandbox that its
    /// own setup had never completed. Defaults to `false`, so a sandbox
    /// created before the field existed is not re-run.
    #[serde(default)]
    pub post_create_pending: bool,
    /// The user written into the sandbox's view (`fleet::mount::Identity`),
    /// recorded so `policy --render` shows the rules it needed.
    #[serde(default)]
    pub identity: Option<crate::fleet::mount::Identity>,
    /// Who the sandbox runs as. `None` for one started before it had an
    /// identity of its own (`status` says legacy), and before `up` decides.
    #[serde(default)]
    pub sandbox_identity: Option<crate::identity::SandboxIdentity>,
    /// The absolute POSIX shell this `up` resolved out of the sandbox's
    /// own closure (`shell::resolve`).
    ///
    /// Recorded because `devcroft shell` runs in the *client* process,
    /// which never resolves an environment — it sends a `SpawnRequest` to
    /// a keeper that is already restricted, so the only place it can
    /// learn what shell that sandbox has is here. `#[serde(default)]` so
    /// a `meta.json` written before this field existed still
    /// deserializes; such a sandbox falls back to the bare name, which is
    /// what it was already doing.
    #[serde(default)]
    pub shell: Option<String>,
    /// The CA bundles granted read-only for TLS (`crate::trust_store`),
    /// recorded so `policy --render` shows them as the backend got them.
    /// `#[serde(default)]`: an older `meta.json` had none.
    #[serde(default)]
    pub trust_store: Vec<String>,
    /// Whether this sandbox runs in a PID namespace of its own with a fresh
    /// procfs (`add-up-pid-namespace`), and so is granted `/proc`. Recorded
    /// for `policy --render`. `#[serde(default)]`: an older sandbox did not.
    #[serde(default)]
    pub own_procfs: bool,
    /// The egress proxy's bound port, when `up` started or reused one for
    /// this sandbox (add-egress-proxy) — `None` when `network.allow` is
    /// empty and no domain filtering was requested. Recorded for the same
    /// reason `resolved_backend` is: a later `up` reusing a still-live
    /// proxy across a `Health::Stale` recovery needs its port back, and
    /// the only other place it lived was this process's own now-gone
    /// memory. `#[serde(default)]` so `meta.json` written before this
    /// field existed still deserializes, reading as "no proxy" until the
    /// next `up` records the truth — correct for every sandbox that
    /// predates this change, since none of them could have started one.
    #[serde(default)]
    pub proxy_port: Option<u16>,
    /// The per-session token this sandbox's proxy requires on every
    /// request, when one is running — companion to `proxy_port` for the
    /// same reuse reason (a `Health::Stale` recovery needs it back, and
    /// this process's memory is the only other place it lived). Without
    /// this, binding the proxy to loopback is not an authorisation
    /// boundary: any local process can reach loopback, so an
    /// unauthenticated proxy lends this sandbox's allowlisted egress to
    /// anything on the host (`add-egress-proxy`, the corrected "two
    /// sandboxes with different allowlists" task). `#[serde(default)]`
    /// so `meta.json` written before this field existed still
    /// deserializes — such a sandbox's proxy (if still alive) predates
    /// authentication and gets replaced rather than reused, since
    /// `ensure_egress_proxy` requires a token to consider a proxy
    /// reusable.
    #[serde(default)]
    pub proxy_token: Option<String>,
    /// Ports devcroft chose for `network.services.<name>.var` requests
    /// (`add-port-allocation`). The first per-sandbox fact that cannot be
    /// re-derived from the manifest and the environment, so `up` carries it
    /// forward from the previous `meta.json` rather than rebuilding it, and
    /// it is gone only with the state (`rm`). Empty for sandboxes recorded
    /// before it existed.
    #[serde(default)]
    pub allocations: Vec<Allocation>,
    /// Service ports granted from the provider's declarations
    /// (`ports::declared_ports`: a `var`-only request in a sandbox with its
    /// own namespace). Recorded so `policy --render` shows what the backend
    /// got, since it is known only once the provider has resolved.
    #[serde(default)]
    pub service_ports: Vec<u16>,
    /// FNV-1a of the policy artifact this `up` wrote into the project
    /// (`services::policy_artifact`), so `why` and `policy --render` on the
    /// host can tell that artifact is this sandbox's current one before
    /// preferring it over reconstructing the policy from this record. The
    /// reconstruction had always missed a grant `up` makes (the keeper
    /// binary's directory), which the artifact, being `up`'s own compiled
    /// policy, does not. Absent for a sandbox brought up before it existed.
    #[serde(default)]
    pub policy_digest: Option<String>,
    /// The user's tooling layer this `up` composed in (`crate::tooling`),
    /// recorded so `policy --render` shows its grant as the backend got it
    /// and `status` can tell when it has changed, however the user
    /// configuration reads now. `None` with no layer, and for a sandbox
    /// brought up before layers existed.
    #[serde(default)]
    pub tools: Option<ToolsRecord>,
    /// The names of the user's credentials this `up` delivered
    /// (`[credentials] env`), never their values: what `up` discloses again
    /// on every run against this sandbox, so an exposure is never invisible
    /// because the sandbox was already up.
    #[serde(default)]
    pub credentials: Vec<String>,
    /// The brokered credentials this `up` routed through the proxy
    /// (`[[credentials.broker]]`), as declared, never their values. What
    /// `up` discloses again on every run, and what decides whether a live
    /// proxy can be reused: its routes are the ones it was started with.
    #[serde(default)]
    pub brokers: Vec<crate::config::BrokerDecl>,
    /// Where each base name (shell and userland) resolves in this sandbox,
    /// by name and by absolute path (`add-runtime-provenance`). `None` for a
    /// sandbox brought up before the record existed, which `status` reports
    /// as "not recorded" rather than computing it from another source.
    #[serde(default)]
    pub base_runtime: Option<crate::runtime::provenance::Record>,
    /// The runtime generation the keeper was started with
    /// (`add-own-userland` D2). It keeps it until `up --recreate`, whatever
    /// binary is installed later; `None` for a sandbox started before the
    /// runtime existed.
    #[serde(default)]
    pub runtime_generation: Option<u32>,
    /// Content-addressed runtime object ID under
    /// `~/.local/share/devcroft-artifacts/runtime/` (`pin-runtime-artifact-binary`).
    #[serde(default)]
    pub runtime_object_id: Option<String>,
    /// Content-addressed agent recipe object ID under
    /// `~/.local/share/devcroft-artifacts/agents/` (`add-agent-packages`).
    #[serde(default)]
    pub agent_object_id: Option<String>,
    /// Selected/disabled/unset agent package state recorded for this sandbox.
    #[serde(default)]
    pub agent_state: AgentMetaState,
    /// Shared-mode (Mode 1) agent provenance: every recipe ever run in this
    /// sandbox's HOME mapped to its relative `state_paths`, retained until `rm`.
    #[serde(default)]
    pub mode1_recipes: std::collections::BTreeMap<String, Vec<String>>,
    /// Protocol version supported by the running keeper (2 = supports
    /// `SpawnRequest.unset_env`, 3 = `SpawnRequest.temp_env`).
    #[serde(default)]
    pub keeper_protocol_version: u32,
    /// `requires.runtime_env` variables authorized via `[agent] strip_runtime_env` at `up`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_stripped_runtime_env: Vec<String>,
    /// The `bash` `up` resolved for a recipe that declares
    /// `requires.shell_env`; every launch of the agent uses it
    /// (`add-agent-bash-shell` D2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_shell: Option<String>,
    /// Minimal host loader/libc paths required by [`Self::runtime_object_id`].
    #[serde(default)]
    pub runtime_host_libraries: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_temp: Option<String>,
    /// Opt-in, read-only, non-executable macOS SDK grant resolved by
    /// devcroft itself (`add-pixi-macos-sdkroot`, `Origin::HostMacosSdk`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macos_sdk_grant: Option<String>,
    /// The sandbox's Homebrew prefix `/opt/zb/<id>`, granted read-write
    /// with origin `brew:prefix` (`crate::brew_prefix`, `research-brew`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brew_prefix: Option<String>,
    /// brew's hosts allowed with origin `brew:network` at `up`
    /// (`add-brew-package-layer` D8), as enforced, so `policy --render`
    /// rebuilds them even if the manifest changed since.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub brew_hosts: Vec<String>,
    /// What an older devcroft granted for the host's shell. Never written
    /// now; read so the first `up` after can say it is gone.
    #[serde(default)]
    pub host_shell_grants: Vec<String>,
    /// The session locale `up` resolved (`add-session-locale` D7). Absent
    /// in a sandbox brought up before it was recorded: "not recorded",
    /// never "none".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_locale: Option<crate::locale::SessionLocale>,
    /// Whether this generation started `trusted` or `untrusted`
    /// (`add-manifest-approval` D8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_state: Option<crate::trust::TrustState>,
    /// SHA-256 of the manifest bytes parsed for this generation
    /// (`add-manifest-approval` D1, D8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    /// Unix timestamp of the approval active when this generation started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_timestamp: Option<u64>,
    /// Manifest keys cleared by admission because the checkout was untrusted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_applied: Vec<crate::trust::NotApplied>,
    /// How `devcroft.toml` is protected in the sandbox (for `status`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_visibility: Option<String>,
    /// The environment provider name active when this generation started
    /// (`add-ux-diagnostics`). Absent in legacy `meta.json` records and never
    /// backfilled from the current manifest on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Whether this generation actually ran in its own private network
    /// namespace (`Some(true)`), shared the host loopback (`Some(false)`),
    /// or predates recording (`None` -> `"unknown"`, never guessed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_isolated: Option<bool>,
    /// Manifest `[network] ports` effective when this generation started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declared_ports: Vec<u16>,
    /// Resolved service-to-port bindings active for this generation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_port_bindings: Vec<ServicePortBinding>,
}

/// One resolved service-to-port mapping persisted at `up`
/// (`add-ux-diagnostics-phase3` D1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServicePortBinding {
    pub service: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub var: Option<String>,
    pub port: u16,
    /// `"allocated"` or `"service_port"`.
    pub source: String,
}

/// Persisted agent selection state in [`Meta`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentMetaState {
    /// Legacy sandbox or sandbox created before any `[agent]` existed.
    #[default]
    Unset,
    /// User explicitly opted out with `--no-agent`.
    Disabled,
    /// Resolved recipe snapshot recorded on disk for stable recreation.
    Selected(Box<RecordedAgent>),
}

/// Snapshot of a resolved agent recorded inside [`Meta::agent_state`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedAgent {
    pub recipe: String,
    #[serde(default)]
    pub requested_version: Option<String>,
    pub resolved_version: String,
    pub auth_mode: String,
    pub source: String,
    pub selection_provenance: String,
    pub protocol_version: u32,
    pub object_id: String,
    pub recipe_digest: String,
    pub resolved_recipe: crate::agent_package::ResolvedRecipe,
}

/// One `up`'s tooling layer, as [`Meta::tools`] records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolsRecord {
    pub path: String,
    pub provider: String,
    /// `config` or `flag` (`tooling::Source`): only a layer from the
    /// configuration goes stale when the configuration changes.
    pub source: String,
    pub fingerprint: String,
    pub grants: Vec<String>,
    pub path_entries: Vec<String>,
    /// The layer's names the project's `PATH` provides first.
    #[serde(default)]
    pub shadowed: Vec<String>,
}

/// The digest [`Meta::policy_digest`] records: FNV-1a, 64-bit, stable
/// across builds, which `std`'s hasher is not.
pub fn policy_digest(bytes: &[u8]) -> String {
    let h = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{h:016x}")
}

/// One allocated port: the service whose generated config receives it, and
/// the variable carrying it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allocation {
    pub service: String,
    pub var: String,
    pub port: u16,
}

fn default_resolved_backend() -> String {
    "process".to_string()
}

/// Writes via a same-directory temp file plus `rename`, not a direct
/// `std::fs::write` — found via review while adding
/// `read_only_grants` (add-nix-provider task 3.4): `ps` (status.rs)
/// enumerates and reads *every* sandbox's `meta.json`, including ones
/// belonging to an `up` that is concurrently running elsewhere, and a
/// direct write is not atomic — a reader can observe a truncated or
/// half-written file mid-write and fail to parse it. `rename` within the
/// same directory is atomic on every platform devcroft targets, so a
/// concurrent reader only ever sees the old complete file or the new
/// complete file, never a partial one.
///
/// **This is a whole-file replace, not a merge**, and its one caller
/// (`up`) builds a fresh [`Meta`] literal every time. So any field added
/// here is re-derived at every `up` or it is silently reset — there is no
/// read-modify-write anywhere in this path. Every field today is
/// re-derived, which is why that works; a field that must *persist*
/// across `up` (a sticky allocated port, say) cannot simply be added to
/// the struct, it needs the caller to read the previous value back first.
pub fn write_meta(path: &Path, meta: &Meta) -> io::Result<()> {
    let json = serde_json::to_string_pretty(meta)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)
}

pub fn read_meta(path: &Path) -> io::Result<Option<Meta>> {
    match std::fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// No pidfile: never started, or already cleanly torn down.
    None,
    /// pidfile names a live process and its control socket accepts
    /// connections.
    Healthy(libc::pid_t),
    /// pidfile present but the process is dead, or alive yet unresponsive
    /// (socket refuses connections) — recovery (clear runtime state, then
    /// start fresh) is needed before a plain `up` can proceed.
    Stale(libc::pid_t),
}

/// `(pid, start_time)` — `start_time` is what lets a later reader tell
/// "this pid" from "a different process that happens to have the same
/// number now", see [`process_start_time`]'s doc for why plain `kill(pid,
/// 0)` cannot.
pub fn read_pidfile(path: &Path) -> io::Result<Option<(libc::pid_t, u64)>> {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            let mut parts = s.split_whitespace();
            let pid = parts.next().and_then(|p| p.parse().ok());
            let start_time = parts.next().and_then(|p| p.parse().ok());
            Ok(pid.zip(start_time))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Records `pid` alongside its current start time, read fresh from the
/// OS at write time — never trust a caller-supplied start time, since the
/// whole point is to capture what the kernel says about this specific
/// process right now.
pub fn write_pidfile(path: &Path, pid: libc::pid_t) -> io::Result<()> {
    std::fs::write(path, format!("{pid} {}", process_start_time(pid)?))
}

/// `kill(pid, 0)`: sends no signal, just checks whether the pid could be
/// signaled. `EPERM` still means a live process (just not one we own);
/// only `ESRCH` (and friends) means it's actually gone.
///
/// This alone cannot tell "the process we recorded" from "a different
/// process the kernel has since reused this pid number for" — see
/// `is_same_process`, which is what every caller that is about to
/// *signal* a recorded pid should use instead. Kept as its own function
/// (rather than folded away) because a few callers only ever care about
/// bare liveness of a pid they hold for other reasons (e.g. a test's own
/// freshly-spawned child, checked once, never persisted to disk and read
/// back across a process boundary where reuse could occur).
pub fn is_process_alive(pid: libc::pid_t) -> bool {
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// A process's start time in clock ticks since boot — Linux's
/// `/proc/[pid]/stat`, field 22 (`starttime`), per `proc(5)`. Two
/// different processes can share a pid number at different times, but
/// never the same (pid, start_time) pair at once: the kernel does not
/// reuse a pid until the previous holder has been fully reaped, and
/// start time only increases, so a stale on-disk recording can never
/// coincidentally match a new process's.
///
/// `comm` (field 2) is parenthesized and may itself contain spaces or
/// parentheses, so fields are located from the *last* `)` rather than by
/// naive whitespace splitting — the standard technique `ps`/`top` also
/// use for this file.
///
/// Non-Linux (no `/proc`): returns `0`, a sentinel `is_same_process`
/// treats as "not verifiable here" and falls back to plain liveness —
/// the same protection this project's other platform-dependent checks
/// already state honestly rather than silently degrading (`policy::
/// degraded`'s macOS domain-filtering caveat is the same shape). `0` is
/// not a value a real process can have here: it would mean starting in
/// the same clock tick as the kernel itself booted.
#[cfg(target_os = "linux")]
fn process_start_time(pid: libc::pid_t) -> io::Result<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let after_comm = stat.rfind(')').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected /proc/{pid}/stat format: no ')' found"),
        )
    })?;
    // Field 3 (`state`) is the first field after `comm`'s closing paren;
    // field 22 (`starttime`) is therefore index 22 - 3 = 19 in a
    // zero-indexed split of everything after it.
    stat[after_comm + 1..]
        .split_whitespace()
        .nth(19)
        .and_then(|f| f.parse().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("/proc/{pid}/stat has no parseable starttime field"),
            )
        })
}

#[cfg(not(target_os = "linux"))]
fn process_start_time(_pid: libc::pid_t) -> io::Result<u64> {
    Ok(0)
}

/// Whether `pid` currently identifies the same process it did when
/// `recorded_start_time` was captured (via [`write_pidfile`]) — the check
/// every caller about to *signal* a pid read back from disk must use
/// instead of [`is_process_alive`] alone, per the review that found
/// `down`/`rm`/`up --recreate` would otherwise `SIGTERM`/`SIGKILL`
/// whatever unrelated process a dead keeper's or proxy's pid had since
/// been reused for. `recorded_start_time == 0` (this platform has no
/// `/proc`, see [`process_start_time`]) falls back to liveness, preserving
/// this project's existing (weaker, stated) macOS posture rather than
/// claiming a guarantee this platform can't back — liveness of a process
/// that is running, not a zombie's process-table entry ([`has_exited`]).
pub fn is_same_process(pid: libc::pid_t, recorded_start_time: u64) -> bool {
    if recorded_start_time == 0 {
        return is_process_alive(pid) && !has_exited(pid);
    }
    process_start_time(pid)
        .map(|current| current == recorded_start_time)
        .unwrap_or(false)
        && !has_exited(pid)
}

/// Whether `pid` has exited and only its process-table entry is left (`Z`,
/// or `X` while it is being removed). It keeps its pid and start time until
/// its parent reaps it, so [`is_same_process`] alone called it running.
/// Measured: a sandbox brought up from a process that stays alive (a test
/// calling `up` in-process) left PID 1 a zombie of that process, and `down`
/// waited its whole grace, then signalled the zombie.
#[cfg(target_os = "linux")]
fn has_exited(pid: libc::pid_t) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let after_comm = stat.rfind(')')?;
            stat[after_comm + 1..]
                .split_whitespace()
                .next()
                .map(str::to_owned)
        })
        .is_some_and(|state| state == "Z" || state == "X")
}

/// macOS has no `/proc`. `proc_pidinfo(PROC_PIDTBSDINFO)` fails `ESRCH`
/// for a zombie while `kill(pid, 0)` still succeeds on it (measured
/// 2026-11-22), so that failure is the signal, alongside `SZOMB` should the
/// call ever answer for one. Any other failure (`EPERM`) says nothing about
/// the process and is not read as an exit. Until this existed, `down` from a
/// process that had called `up` in-process waited out its whole grace on
/// macOS, the case the Linux version above was written for.
#[cfg(target_os = "macos")]
fn has_exited(pid: libc::pid_t) -> bool {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is a valid, writable `proc_bsdinfo` of `size` bytes.
    let n =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if n == size {
        return info.pbi_status == libc::SZOMB;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        && unsafe { libc::kill(pid, 0) } == 0
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn has_exited(_pid: libc::pid_t) -> bool {
    false
}

/// A pidfile alone only proves a process with that pid existed *when it
/// was written* — pids get reused, so this cross-checks the recorded
/// start time (see `is_same_process`) before ever calling the result
/// `Healthy`/`Stale` rather than "gone". A successful socket connect adds
/// a second, independent signal for `Healthy` specifically, but `Stale`
/// (pid apparently alive, socket not responding) had no such backstop
/// before this — exactly the case a resurrected unrelated process could
/// otherwise be mistaken for our own.
pub fn health(paths: &StatePaths) -> io::Result<Health> {
    let Some((pid, start_time)) = read_pidfile(&paths.pidfile)? else {
        return Ok(Health::None);
    };
    if !is_same_process(pid, start_time) {
        return Ok(Health::Stale(pid));
    }
    match UnixStream::connect(&paths.socket) {
        Ok(_) => Ok(Health::Healthy(pid)),
        Err(_) => Ok(Health::Stale(pid)),
    }
}

/// Whether a sandbox is ready to admit a session, as `agent acp` must
/// decide it (`add-agent-editor-acp`): from the keeper's answer, never from
/// an accepted connection alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// The pidfile names a live keeper and that keeper answered a `Query`.
    Running,
    /// A lifecycle operation holds the sandbox's lock, or a live keeper
    /// accepts connections but hasn't answered yet.
    Preparing,
    /// No keeper, or a stale one.
    Down,
}

/// Decides [`Liveness`] without starting, waiting on or changing anything.
///
/// The lifecycle lock comes first: `up`, `down` and `rm` hold it for their
/// whole critical section, and a keeper that `up` is still preparing
/// already has a pidfile and a socket. The listener exists before the
/// keeper restricts itself and admits sessions (listener-before-restriction
/// ordering), so a socket that accepts proves nothing; the keeper answers a
/// `Query` only from its accept loop.
pub fn liveness(paths: &StatePaths) -> io::Result<Liveness> {
    if lifecycle_lock_held(&paths.lifecycle_lock)? {
        return Ok(Liveness::Preparing);
    }
    match health(paths)? {
        Health::None | Health::Stale(_) => Ok(Liveness::Down),
        Health::Healthy(_) => Ok(if super::up::keeper_answers(&paths.socket) {
            Liveness::Running
        } else {
            Liveness::Preparing
        }),
    }
}

/// Whether another process holds `path`'s lifecycle lock, probed with a
/// non-blocking shared `flock` that is released at once. A missing lock
/// file is an unheld lock; the file is never created here.
fn lifecycle_lock_held(path: &Path) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    // SAFETY: `file` owns a valid fd for the duration of this call; `flock`
    // neither reads nor writes through it, and closing `file` releases a
    // lock this call took.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
        return Ok(false);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(true)
    } else {
        Err(err)
    }
}

/// Clears everything a dead or unresponsive keeper left behind so a fresh
/// `up` can bind the socket again. Deliberately leaves `profile`/`log`
/// alone: `up` recompiles and overwrites the profile unconditionally on
/// every run, and the log is append-worthy history, not runtime state.
pub fn clear_runtime_state(paths: &StatePaths) -> io::Result<()> {
    let _ = std::fs::remove_file(&paths.pidfile);
    let _ = std::fs::remove_file(&paths.socket);
    // Not the keeper's own pidfile, and not touched by `health()` above,
    // but still runtime state: a stale entry here would make a later
    // `up` believe a proxy from a previous, now-gone run is still owned
    // by this sandbox. **This forgets the proxy; it does not stop it.**
    // Every caller must `terminate_and_wait` the proxy pidfile first —
    // `down`, `--recreate` and stale-keeper recovery all do now; the last
    // did not until a spec review noticed, and a crashed keeper's `up`
    // left the old proxy listening with the old allowlist and token.
    let _ = std::fs::remove_file(&paths.proxy_pidfile);
    // The two listener sockets, for the same reason as `socket` above:
    // they are runtime state, and leaving them makes `down` report a
    // clean stop while a stale socket file remains on disk.
    //
    // Both are re-created (`remove_file` then `bind`) by the next `up`,
    // so this was harmless rather than a bug — but only `socket` was
    // being cleared, which made the three sockets inconsistent for no
    // reason anyone had recorded. `ssh_socket` was already in this state
    // before the proxy existed; `proxy_socket` inherited the omission.
    let _ = std::fs::remove_file(&paths.ssh_socket);
    let _ = std::fs::remove_file(&paths.proxy_socket);
    // `remove_dir_all`, not `remove_file`: this is the pivot-root scratch
    // directory (`StatePaths::mount_root`'s own doc), a directory rather
    // than a socket, and its own doc explains why no unmount is needed
    // first — every mount `construct_view` made stayed confined to the
    // keeper's private namespace and was never visible here.
    let _ = std::fs::remove_dir_all(&paths.mount_root);
    Ok(())
}

/// SIGTERM, then SIGKILL if `pid` is still alive after `grace`. Used both
/// by `up --recreate` (replacing a running keeper) and by `down`/`rm`
/// (lifecycle::terminate) — the exact "escalating SIGTERM to SIGKILL
/// after a grace period" the lifecycle spec's teardown requirement names.
/// Reads `pidfile`, verifies it still names the same process it did when
/// written (`is_same_process` — a pid whose identity can't be confirmed
/// is left alone entirely, on the theory that the number may by now
/// belong to something devcroft never spawned), and only then signals
/// it. Takes the pidfile itself rather than a bare `pid_t` specifically
/// so every caller re-reads and re-verifies at the moment of signaling
/// rather than trusting a pid a caller extracted from `Health` (or from
/// its own earlier `read_pidfile` call) some indeterminate time earlier
/// — narrowing, not just moving, the reuse window the missing check
/// originally left open.
///
/// A no-op if the pidfile is absent or already stale — callers no longer
/// need their own liveness check before calling this.
pub fn terminate_and_wait(pidfile: &Path, grace: Duration) {
    let Ok(Some((pid, start_time))) = read_pidfile(pidfile) else {
        return;
    };
    if !is_same_process(pid, start_time) {
        return;
    }
    terminate_and_wait_pid(pid, start_time, grace);
}

/// The actual SIGTERM-then-SIGKILL escalation, re-checking identity (not
/// just liveness) at each step — the process could exit and its pid be
/// reused by something else *during* the grace period, not only before
/// this function was called.
fn terminate_and_wait_pid(pid: libc::pid_t, start_time: u64, grace: Duration) {
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if !is_same_process(pid, start_time) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if is_same_process(pid, start_time) {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    /// A recipe without `temp_env` runs on a protocol-2 keeper, so an
    /// upgrade doesn't force its sandbox to recreate; one with it needs 3.
    #[test]
    fn only_a_temp_env_recipe_needs_keeper_protocol_three() {
        assert_eq!(super::required_keeper_protocol(&[]), 2);
        assert_eq!(super::required_keeper_protocol(&["X_TMP".into()]), 3);
        const { assert!(super::KEEPER_PROTOCOL_VERSION >= 3) };
    }

    /// A child that has exited but is not reaped keeps its pid and start
    /// time; it is still not the running process its pidfile names.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_unreaped_child_is_not_the_same_process() {
        let child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let start = process_start_time(pid).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !has_exited(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(has_exited(pid), "the child should be a zombie by now");
        assert!(!is_same_process(pid, start));
        drop(child);
    }

    use super::*;
    use std::os::unix::net::UnixListener;

    /// Short and hash-based rather than `name` verbatim: a unix socket
    /// path has a low, OS-enforced length ceiling (macOS's `SUN_LEN` is
    /// 104 bytes for the *whole* path) that a descriptive test name plus
    /// a deep host `TMPDIR` can blow through — confirmed failing with
    /// `InvalidInput: path must be shorter than SUN_LEN` on macOS under a
    /// long `TMPDIR`. `name` still selects the hash, so distinct test
    /// names still get distinct (collision-free in practice, for this
    /// small fixed set) directories.
    fn tempdir(name: &str) -> StatePaths {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        name.hash(&mut hasher);
        let dir = std::env::temp_dir().join(format!(
            "dcst-{:08x}-{}",
            hasher.finish() as u32,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        StatePaths::in_dir(dir)
    }

    /// A process blocked on the lock while its holder removes the file must
    /// not wake holding a lock on the unlinked inode: a newcomer would then
    /// create a fresh file at the path and lock that, and the two would
    /// hold "the" lock at once. The waiter instead re-checks the path after
    /// its `flock` and retries, so whoever holds the lock holds it on the
    /// file that is actually there, and a non-blocking attempt on that file
    /// fails.
    #[test]
    fn a_waiter_on_a_removed_lock_ends_up_holding_the_file_at_the_path() {
        let paths = tempdir("lock-remove-race");
        let lock_path = paths.root.join("race.lock");
        let first = acquire_lifecycle_lock(&lock_path).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let waiter_path = lock_path.clone();
        let waiter = std::thread::spawn(move || {
            let held = acquire_lifecycle_lock(&waiter_path).unwrap();
            tx.send(()).unwrap();
            // Keep holding until the main thread has probed.
            std::thread::sleep(std::time::Duration::from_secs(2));
            drop(held);
        });
        // Let the waiter open the file and block in `flock` on it.
        std::thread::sleep(std::time::Duration::from_millis(300));
        first.remove();
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("the waiter never acquired the lock");

        let probe = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .unwrap();
        // SAFETY: a valid fd for the duration of the call.
        let rc = unsafe {
            libc::flock(
                std::os::fd::AsRawFd::as_raw_fd(&probe),
                libc::LOCK_EX | libc::LOCK_NB,
            )
        };
        assert_eq!(
            rc, -1,
            "the file at the path was not locked: the waiter held a lock on the removed inode"
        );
        waiter.join().unwrap();
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    /// The traversal this check exists to close, confirmed live at the
    /// CLI level (`devcroft rm ../VICTIM --yes` recursively deleting a
    /// directory outside the state root) and here at the unit level so
    /// the guarantee doesn't depend on remembering to check at every
    /// call site — `StatePaths::new` is the one place every caller
    /// (`rm`, `down`, `exec`, `shell`, `ssh::proxy`'s hostname parsing)
    /// necessarily passes through.
    #[test]
    fn new_rejects_path_traversal() {
        for bad in ["../../etc", "..", "foo/../bar", "/etc/passwd"] {
            match StatePaths::new(bad) {
                Err(e) => assert_eq!(
                    e.kind(),
                    io::ErrorKind::InvalidInput,
                    "{bad:?} must be rejected, not joined into a state path"
                ),
                Ok(_) => panic!("{bad:?} must be rejected, not joined into a state path"),
            }
        }
    }

    #[test]
    fn new_rejects_empty_and_uppercase_and_overlong_names() {
        assert!(StatePaths::new("").is_err());
        assert!(StatePaths::new("Has-Upper").is_err());
        assert!(StatePaths::new(&"a".repeat(33)).is_err());
    }

    #[test]
    fn new_accepts_an_ordinary_slug() {
        assert!(StatePaths::new("my-project-1").is_ok());
    }

    #[test]
    fn pidfile_roundtrips() {
        let paths = tempdir("pidfile-roundtrip");
        assert_eq!(read_pidfile(&paths.pidfile).unwrap(), None);

        // A real pid, not an arbitrary number: `write_pidfile` now reads
        // `/proc/<pid>/stat` to capture a real start time, which a made-up
        // pid has none of.
        let pid = std::process::id() as libc::pid_t;
        write_pidfile(&paths.pidfile, pid).unwrap();
        let (read_pid, start_time) = read_pidfile(&paths.pidfile).unwrap().unwrap();
        assert_eq!(read_pid, pid);
        assert!(is_same_process(pid, start_time));
    }

    #[test]
    fn is_process_alive_true_for_self_false_after_child_exits() {
        assert!(is_process_alive(std::process::id() as libc::pid_t));

        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        child.wait().unwrap();
        assert!(!is_process_alive(pid));
    }

    #[test]
    fn meta_roundtrips() {
        let paths = tempdir("meta-roundtrip");
        assert_eq!(read_meta(&paths.meta).unwrap(), None);

        let meta = Meta {
            mise_object_id: None,
            pixi_object_id: None,
            project_root: "/proj".to_string(),
            env_fingerprint: "abc123".to_string(),
            read_only_grants: vec!["/nix/store".to_string()],
            resolved_backend: "process".to_string(),
            declared_services: Vec::new(),
            ran_activation_hook: false,
            activation_provisioned: false,
            post_create_pending: false,
            identity: None,
            sandbox_identity: None,
            shell: None,
            trust_store: Vec::new(),
            own_procfs: false,
            proxy_port: None,
            proxy_token: None,
            allocations: Vec::new(),
            service_ports: Vec::new(),
            policy_digest: None,
            tools: None,
            credentials: Vec::new(),
            brokers: Vec::new(),
            base_runtime: None,
            host_shell_grants: Vec::new(),
            session_locale: None,
            runtime_generation: None,
            runtime_object_id: None,
            agent_object_id: None,
            agent_state: AgentMetaState::default(),
            mode1_recipes: Default::default(),
            keeper_protocol_version: KEEPER_PROTOCOL_VERSION,
            agent_stripped_runtime_env: Vec::new(),
            agent_shell: None,
            runtime_host_libraries: Vec::new(),
            local_temp: None,
            macos_sdk_grant: None,
            brew_prefix: None,
            brew_hosts: Vec::new(),
            trust_state: None,
            manifest_sha256: None,
            approval_timestamp: None,
            not_applied: Vec::new(),
            manifest_visibility: None,
            provider: Some("flox".to_string()),
            network_isolated: Some(true),
            declared_ports: vec![3000],
            service_port_bindings: Vec::new(),
        };
        write_meta(&paths.meta, &meta).unwrap();
        assert_eq!(read_meta(&paths.meta).unwrap(), Some(meta));
    }

    #[test]
    fn write_meta_leaves_no_tmp_file_behind() {
        // Proves the write actually goes through the rename path (not
        // just a direct write that happens to succeed) — a leftover
        // `.json.tmp` would mean the rename step was skipped or failed
        // silently.
        let paths = tempdir("meta-atomic");
        let meta = Meta {
            mise_object_id: None,
            pixi_object_id: None,
            project_root: "/proj".to_string(),
            env_fingerprint: "abc123".to_string(),
            read_only_grants: Vec::new(),
            resolved_backend: "process".to_string(),
            declared_services: Vec::new(),
            ran_activation_hook: false,
            activation_provisioned: false,
            post_create_pending: false,
            identity: None,
            sandbox_identity: None,
            shell: None,
            trust_store: Vec::new(),
            own_procfs: false,
            proxy_port: None,
            proxy_token: None,
            allocations: Vec::new(),
            service_ports: Vec::new(),
            policy_digest: None,
            tools: None,
            credentials: Vec::new(),
            brokers: Vec::new(),
            base_runtime: None,
            host_shell_grants: Vec::new(),
            session_locale: None,
            runtime_generation: None,
            runtime_object_id: None,
            agent_object_id: None,
            agent_state: AgentMetaState::default(),
            mode1_recipes: Default::default(),
            keeper_protocol_version: KEEPER_PROTOCOL_VERSION,
            agent_stripped_runtime_env: Vec::new(),
            agent_shell: None,
            runtime_host_libraries: Vec::new(),
            local_temp: None,
            macos_sdk_grant: None,
            brew_prefix: None,
            brew_hosts: Vec::new(),
            trust_state: None,
            manifest_sha256: None,
            approval_timestamp: None,
            not_applied: Vec::new(),
            manifest_visibility: None,
            provider: Some("flox".to_string()),
            network_isolated: Some(true),
            declared_ports: vec![3000],
            service_port_bindings: Vec::new(),
        };
        write_meta(&paths.meta, &meta).unwrap();
        assert!(!paths.meta.with_extension("json.tmp").exists());
    }

    #[test]
    fn meta_deserializes_without_read_only_grants_field() {
        // Backward compat for meta.json written before this field existed
        // (`#[serde(default)]`) — a real file from before add-nix-provider,
        // not a synthetic shape.
        let paths = tempdir("meta-old-shape");
        std::fs::write(
            &paths.meta,
            r#"{"project_root":"/proj","env_fingerprint":"abc123"}"#,
        )
        .unwrap();
        let meta = read_meta(&paths.meta).unwrap().unwrap();
        assert_eq!(meta.project_root, "/proj");
        assert!(meta.read_only_grants.is_empty());
        // Every sandbox from before the hardened tier existed was, by
        // definition, a process-tier one.
        assert_eq!(meta.resolved_backend, "process");
    }

    #[test]
    fn health_is_none_without_a_pidfile() {
        let paths = tempdir("health-none");
        assert_eq!(health(&paths).unwrap(), Health::None);
    }

    #[test]
    fn health_is_stale_when_pid_is_dead() {
        let paths = tempdir("health-stale-dead-pid");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id() as libc::pid_t;
        child.wait().unwrap();
        // Not `write_pidfile`: it reads the *live* process's start time,
        // which a pid already dead by this point has none of — see
        // `status.rs`'s identical test for why.
        std::fs::write(&paths.pidfile, format!("{dead_pid} 1")).unwrap();

        assert_eq!(health(&paths).unwrap(), Health::Stale(dead_pid));
    }

    #[test]
    fn health_is_stale_when_pid_alive_but_socket_unresponsive() {
        let paths = tempdir("health-stale-orphan-socket"); // socket never bound
        write_pidfile(&paths.pidfile, std::process::id() as libc::pid_t).unwrap();

        assert_eq!(
            health(&paths).unwrap(),
            Health::Stale(std::process::id() as libc::pid_t)
        );
    }

    #[test]
    fn health_is_healthy_when_pid_alive_and_socket_accepts() {
        let paths = tempdir("health-healthy");
        let _listener = UnixListener::bind(&paths.socket).unwrap();
        write_pidfile(&paths.pidfile, std::process::id() as libc::pid_t).unwrap();

        assert_eq!(
            health(&paths).unwrap(),
            Health::Healthy(std::process::id() as libc::pid_t)
        );
    }

    /// `agent acp`'s readiness (`add-agent-editor-acp` task 1.2): down
    /// without a keeper; preparing while another process holds the
    /// lifecycle lock, or while a live keeper's socket accepts but doesn't
    /// answer; running only once it answers `Query`.
    #[test]
    fn liveness_comes_from_the_lock_and_the_keepers_answer() {
        let paths = tempdir("liveness");
        assert_eq!(liveness(&paths).unwrap(), Liveness::Down);
        assert!(
            !paths.lifecycle_lock.exists(),
            "probing must not create the lock file"
        );

        let held = acquire_lifecycle_lock(&paths.lifecycle_lock).unwrap();
        assert_eq!(liveness(&paths).unwrap(), Liveness::Preparing);
        drop(held);
        assert_eq!(liveness(&paths).unwrap(), Liveness::Down);

        // A listener that accepts and never answers: the keeper before its
        // accept loop.
        let listener = UnixListener::bind(&paths.socket).unwrap();
        write_pidfile(&paths.pidfile, std::process::id() as libc::pid_t).unwrap();
        assert_eq!(
            health(&paths).unwrap(),
            Health::Healthy(std::process::id() as libc::pid_t)
        );
        assert_eq!(liveness(&paths).unwrap(), Liveness::Preparing);

        // A fresh listener (the old backlog holds the probes above) that
        // answers `Query` as the accept loop does.
        drop(listener);
        std::fs::remove_file(&paths.socket).unwrap();
        let listener = UnixListener::bind(&paths.socket).unwrap();
        let answering = std::thread::spawn(move || {
            use crate::keeper::protocol::{self, Frame, QueryResult};
            for _ in 0..4 {
                let (mut conn, _) = listener.accept().unwrap();
                if matches!(protocol::read_frame(&mut conn), Ok(Frame::Query)) {
                    let _ = protocol::write_frame(
                        &mut conn,
                        &Frame::QueryResult(QueryResult {
                            uptime_secs: 1,
                            sessions: vec![],
                        }),
                    );
                    return;
                }
            }
        });
        // `health` itself connects once and sends nothing; the second
        // connection carries the `Query`.
        assert_eq!(liveness(&paths).unwrap(), Liveness::Running);
        answering.join().unwrap();
    }

    #[test]
    fn clear_runtime_state_removes_pidfile_and_socket_but_keeps_profile() {
        let paths = tempdir("clear-runtime-state");
        // `clear_runtime_state` just removes the file unconditionally —
        // an arbitrary, not-necessarily-real pid is fine here, unlike
        // `write_pidfile` (which now reads a real process's start time).
        std::fs::write(&paths.pidfile, "1234 1").unwrap();
        let _listener = UnixListener::bind(&paths.socket).unwrap();
        std::fs::write(&paths.profile, "{}").unwrap();

        clear_runtime_state(&paths).unwrap();

        assert!(!paths.pidfile.exists());
        assert!(!paths.socket.exists());
        assert!(paths.profile.exists());
    }

    #[test]
    fn terminate_and_wait_kills_a_live_process() {
        let paths = tempdir("terminate-live");
        let mut child = std::process::Command::new("sleep")
            .arg("100")
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        write_pidfile(&paths.pidfile, pid).unwrap();
        assert!(is_process_alive(pid));

        // A signaled process is a zombie (kill(pid, 0) still "succeeds")
        // until something reaps it; here that's this thread, standing in
        // for init reparenting + reaping a detached keeper in production
        // (`up` never waits on the keeper it spawns either — see up.rs).
        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });

        terminate_and_wait(&paths.pidfile, Duration::from_secs(2));
        reaper.join().unwrap();

        assert!(!is_process_alive(pid));
    }

    /// The bug this whole mechanism exists to close: a pidfile naming a
    /// pid that is very much alive, but is no longer (or never was) the
    /// process devcroft recorded — the `is_same_process` check must
    /// refuse to signal it, however "live" `kill(pid, 0)` alone would
    /// say it is.
    #[test]
    fn terminate_and_wait_does_not_signal_a_mismatched_recording() {
        let paths = tempdir("terminate-mismatch");
        let mut child = std::process::Command::new("sleep")
            .arg("100")
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        // A pidfile naming this real, live pid but with a start time that
        // cannot be its real one — standing in for "this pid has since
        // been reused by an unrelated process" without needing to
        // actually wait for a real reuse to occur, which isn't
        // deterministically producible in a test.
        std::fs::write(&paths.pidfile, format!("{pid} 1")).unwrap();

        terminate_and_wait(&paths.pidfile, Duration::from_millis(200));

        assert!(
            is_process_alive(pid),
            "a pid whose recorded start time doesn't match must not be signaled"
        );
        child.kill().unwrap();
        let _ = child.wait();
    }

    #[test]
    fn terminate_and_wait_is_a_no_op_without_a_pidfile() {
        let paths = tempdir("terminate-absent");
        // Must not panic or error — every current caller relies on this
        // being safe to call unconditionally, with no separate liveness
        // check of their own beforehand.
        terminate_and_wait(&paths.pidfile, Duration::from_millis(50));
    }

    #[test]
    fn is_same_process_false_after_the_process_exits() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let start_time = process_start_time(pid).unwrap_or(0);
        child.wait().unwrap();
        assert!(!is_same_process(pid, start_time));
    }
}
