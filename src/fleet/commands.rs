//! What `devcroft fleet up | ls | stop` do, as library calls the CLI stays
//! thin over, and that tests can drive with an injected provider.
//!
//! **Each agent works on its own clone of the project** (the
//! `workspace-isolation` spec), at `<repo>/.devcroft/fleet/<id>`: in the
//! repository's artifact directory, made self-ignoring. Not in
//! devcroft's data dir, where the fleet's state lives, because the baseline
//! denies that dir to every sandbox. A `git clone --local` hardlinks the
//! object store, so a clone costs its checkout, not the history. Only
//! committed content is carried, which is what makes each agent's work a
//! reviewable diff against a known commit. Workspaces outlive their agents:
//! stopping an agent must not throw away what it did.
//!
//! This is the minimal form of D7. The shared bare mirror, GC control and
//! upstream-remote handling are still group 4's.
//!
//! **The cgroup root is given, not discovered.** Finding the delegated
//! subtree is systemd's half (D6), which needs a VM. `up` records the root
//! in `fleet.json`, so `ls` and `stop` do not need it again.
//!
//! **A fleet belongs to one project, and one command at a time.** State is
//! keyed by sandbox name, which two checkouts of one repository share, so
//! `fleet.json` records the project too, and every command refuses a fleet
//! recorded for another one, as `up` refuses a sandbox recorded for another
//! root. And every command holds the fleet's lock (`FleetLock`) for as
//! long as it reads or changes agent state: without it, two `up`s computed
//! the same next ID, and an `ls` during an `up` took the half-started
//! agent's directory for a crashed start and removed it.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use super::cgroup::Limits;
use super::project::{PrepareError, prepare};
use super::supervisor::{AgentStatus, Supervisor};
use crate::config::Manifest;
use crate::provider::ProviderEntry;

/// A fleet command's failure, by the error contract's layers.
#[derive(Debug)]
pub enum FleetError {
    /// Usage or manifest: exit 2.
    Config(String),
    /// The environment could not be resolved: exit 3.
    Provider(String),
    /// Namespaces, cgroups or the sandbox itself: exit 4.
    Backend(String),
}

impl FleetError {
    /// The exit code the error contract assigns this layer.
    pub fn exit_code(&self) -> i32 {
        match self {
            FleetError::Config(_) => 2,
            FleetError::Provider(_) => 3,
            FleetError::Backend(_) => 4,
        }
    }
}

impl std::fmt::Display for FleetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FleetError::Config(m) => write!(f, "config: {m}"),
            FleetError::Provider(m) => write!(f, "provider: {m}"),
            FleetError::Backend(m) => write!(f, "backend: {m}"),
        }
    }
}

impl std::error::Error for FleetError {}

impl From<PrepareError> for FleetError {
    fn from(e: PrepareError) -> Self {
        match e {
            PrepareError::Config(m) => FleetError::Config(m),
            PrepareError::Provider(e) => FleetError::Provider(e.to_string()),
        }
    }
}

fn backend(e: io::Error) -> FleetError {
    FleetError::Backend(e.to_string())
}

/// What `fleet up` needs besides the provider.
pub struct UpRequest<'a> {
    pub manifest: &'a Manifest,
    pub project_root: &'a Path,
    /// The delegated cgroup v2 subtree the fleet's node goes under.
    pub cgroup_root: &'a Path,
    pub agents: usize,
    /// `false` keeps the host root (D2a's other strategy).
    pub view: bool,
    /// The devcroft binary each agent runs as its keeper.
    pub exe: &'a Path,
    /// The client public key every agent's SSH server accepts.
    pub authorized_key_pem: &'a str,
    /// Where the fleet's state lives; `lifecycle::fleet_state_dir` in the
    /// CLI.
    pub state_dir: &'a Path,
    /// Every agent's cgroup limits.
    pub limits: Limits,
    /// The whole fleet's, over what it already has: a limit not given
    /// keeps the one recorded.
    pub fleet_limits: super::cgroup::FleetLimits,
    /// Every agent's wall-clock limit, from its start; `None` for none.
    pub timeout: Option<std::time::Duration>,
    /// A command to run as each new agent's first task, once it is up.
    pub task: Option<Vec<String>>,
}

/// What `up` did: the agents it started, and the limits it was asked for
/// that this host cannot apply (reported, never dropped quietly).
#[derive(Debug)]
pub struct UpOutcome {
    pub started: Vec<Started>,
    /// The whole fleet's limits as applied, and which of them were the
    /// host-derived defaults (`FleetLimits::host_defaults`), to say so.
    pub fleet_limits: super::cgroup::FleetLimits,
    pub defaulted: Vec<&'static str>,
    pub degraded: Vec<super::cgroup::Degraded>,
}

/// One agent `up` started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub id: String,
    pub workspace: PathBuf,
    /// How its services came up; `up` returns only once each agent's are
    /// ready, have failed, or have run out of time.
    pub services: ServicesOutcome,
    /// Why the agent did not start, when its keeper never answered: a hook
    /// that failed, or no answer within `READY_BUDGET`. `None` when it is
    /// up and serving.
    pub failed: Option<String>,
    /// The task `up` started in it, when given one (`UpRequest::task`).
    pub task: Option<String>,
}

/// Where an agent's services stood when `up` stopped waiting for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServicesOutcome {
    /// It declares none.
    None,
    /// Every service is running and past its readiness probe, or is a
    /// one-shot job that finished cleanly.
    Ready,
    /// These failed (or were skipped because a dependency failed). The
    /// agent stays up, as a sandbox does: a failed service must not take
    /// the agent's sessions with it.
    Failed(Vec<(String, String)>),
    /// Not ready within [`READY_BUDGET`]; each service's state.
    NotReady(Vec<(String, String)>),
}

/// How long `up` waits for an agent's services to be ready. Generous: a
/// database initialising its data directory on first start is the case
/// this is for.
pub const READY_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);

/// How long a service without a readiness probe must stay up before `up`
/// calls it ready: long enough to catch one that dies at start, which is
/// the most common way a service fails.
const SETTLE: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Serialize, Deserialize)]
struct FleetFile {
    cgroup_root: PathBuf,
    /// The project the fleet was started for, canonical. Absent in a
    /// `fleet.json` written before it was recorded, which the next `up`
    /// fills in.
    #[serde(default)]
    project_root: Option<PathBuf>,
    /// The whole fleet's limits, kept here because the node that holds them
    /// does not survive a reboot: a fleet recreated on a new node gets them
    /// back rather than silently running uncapped.
    #[serde(default)]
    limits: super::cgroup::FleetLimits,
}

/// A fleet's lock, held for a command's whole critical section. `flock`,
/// like `lifecycle::acquire_lifecycle_lock` and for its reason: the kernel
/// releases it however the holder dies, so a crashed command never leaves
/// a fleet locked. **Beside the state directory, not in it**, because
/// `rm --all` removes that directory while holding the lock.
struct FleetLock(#[allow(dead_code)] std::fs::File);

fn lock(state_dir: &Path) -> Result<FleetLock, FleetError> {
    use std::os::fd::AsRawFd;
    let name = state_dir
        .file_name()
        .ok_or_else(|| FleetError::Backend(format!("{} has no name", state_dir.display())))?;
    let path = state_dir.with_file_name(format!("{}.lock", name.to_string_lossy()));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(backend)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(backend)?;
    let flock = |op| {
        // SAFETY: `file` owns a valid fd for the duration of this call.
        if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    match flock(libc::LOCK_EX | libc::LOCK_NB) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            // Said, because the wait can be long: an `up` holds the lock
            // while it resolves each agent's environment.
            eprintln!("devcroft fleet: waiting for another fleet command on this fleet to finish");
            flock(libc::LOCK_EX).map_err(backend)?;
        }
        Err(e) => return Err(backend(e)),
    }
    Ok(FleetLock(file))
}

/// `project_root`, canonical where it can be, as the fleet records it.
fn canonical(project_root: &Path) -> PathBuf {
    project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf())
}

/// Refuse a fleet recorded for another project: acting on it would stop,
/// list or remove another checkout's agents, and `up` would add clones of
/// this one to them.
fn ensure_same_project(
    file: &FleetFile,
    sandbox_name: &str,
    project_root: &Path,
) -> Result<(), FleetError> {
    match &file.project_root {
        Some(recorded) if *recorded != canonical(project_root) => Err(FleetError::Config(format!(
            "the fleet for sandbox '{name}' belongs to a different project\n  \
             recorded: {recorded}\n   current: {current}\n\
             two checkouts sharing a `[sandbox].name` share a fleet; remove it from the \
             recorded project with `devcroft fleet rm --all`, or give this one its own \
             `[sandbox].name`",
            name = sandbox_name,
            recorded = recorded.display(),
            current = canonical(project_root).display(),
        ))),
        _ => Ok(()),
    }
}

fn read_fleet_file(state_dir: &Path) -> Result<Option<FleetFile>, FleetError> {
    match std::fs::read(state_dir.join("fleet.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| FleetError::Backend(format!("fleet.json: {e}"))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(backend(e)),
    }
}

/// The fleet node's name under the cgroup root, one per sandbox name.
fn node_name(sandbox_name: &str) -> String {
    format!("fleet-{sandbox_name}")
}

/// Start `agents` agents on fresh clones of the project. Stops at the first
/// failure; agents already started keep running and are listed in it.
pub fn up(provider: &dyn ProviderEntry, req: &UpRequest) -> Result<UpOutcome, FleetError> {
    if req.agents == 0 {
        return Err(FleetError::Config("--agents must be at least 1".into()));
    }
    // The control plane's share of the budget it runs in (`PIDS_FLOOR`).
    for (flag, pids) in [
        ("--pids", req.limits.pids_max),
        ("--fleet-pids", req.fleet_limits.pids_max),
    ] {
        if let Some(n) = pids.filter(|n| *n < super::cgroup::PIDS_FLOOR) {
            return Err(FleetError::Config(format!(
                "{flag} {n} is below {}: an agent's keeper and SSH server share its process \
                 budget with its workload, and below that a shell cannot be counted on to start",
                super::cgroup::PIDS_FLOOR
            )));
        }
    }
    let mut limits = req.limits.clone();
    limits
        .pids_max
        .get_or_insert(super::cgroup::AGENT_PIDS_DEFAULT);
    crate::policy::check_project_root_against_baseline_denials(req.project_root)
        .map_err(|e| FleetError::Config(e.to_string()))?;
    if let Some(warning) = crate::fleet::check_agent_selection_warning()
        .map_err(|e| FleetError::Config(e.to_string()))?
    {
        eprintln!("devcroft fleet: warning: {warning}");
    }
    require_git_repository(req.project_root)?;
    if !req.view {
        refuse_host_root_with_a_daemon()?;
    }
    preflight(req.cgroup_root, req.exe)?;

    // Once for the fleet, not once per agent: every clone has the same one.
    if provider.static_name() == "flox"
        && let Some(warning) = crate::provider::flox::profile_warning(req.project_root)
    {
        eprintln!("devcroft fleet: warning: {warning}");
    }

    let lock = lock(req.state_dir)?;
    let mut fleet_limits = req.fleet_limits;
    // Checked before anything is written: the first version overwrote
    // `fleet.json` first, so a second checkout's `up` moved the fleet to
    // its own cgroup root and added its clones to the first one's agents.
    if let Some(existing) = read_fleet_file(req.state_dir)? {
        ensure_same_project(&existing, &req.manifest.sandbox.name, req.project_root)?;
        fleet_limits = existing.limits.overridden_by(req.fleet_limits);
        // A root that is gone holds no live agents, so the fleet may move:
        // its records are settled and the new root recorded. A root that
        // still exists may hold them, and moving would orphan them.
        if existing.cgroup_root != req.cgroup_root && !existing.cgroup_root.exists() {
            super::supervisor::settle_offline(req.state_dir).map_err(backend)?;
        } else if existing.cgroup_root != req.cgroup_root {
            return Err(FleetError::Config(format!(
                "the fleet for sandbox '{}' runs under cgroup root {}, not {}; its agents' \
                 leaves are there. Pass that root, or remove the fleet with \
                 `devcroft fleet rm --all` first",
                req.manifest.sandbox.name,
                existing.cgroup_root.display(),
                req.cgroup_root.display(),
            )));
        }
    }
    // What is neither given nor recorded comes from the host, and is then
    // recorded like any limit: the next `up` keeps it.
    let (fleet_limits, defaulted) =
        fleet_limits.filled_from(super::cgroup::FleetLimits::host_defaults());
    std::fs::create_dir_all(req.state_dir).map_err(backend)?;
    let fleet_file = serde_json::to_vec_pretty(&FleetFile {
        cgroup_root: req.cgroup_root.to_path_buf(),
        project_root: Some(canonical(req.project_root)),
        limits: fleet_limits,
    })
    .map_err(|e| FleetError::Backend(e.to_string()))?;
    std::fs::write(req.state_dir.join("fleet.json"), fleet_file).map_err(backend)?;

    let mut sup = Supervisor::open(
        req.state_dir,
        req.cgroup_root,
        &node_name(&req.manifest.sandbox.name),
        req.exe,
    )
    .map_err(backend)?;
    // Before any agent starts, so none runs outside the fleet's cap.
    sup.set_fleet_limits(&fleet_limits).map_err(backend)?;

    let mut started = Vec::new();
    for _ in 0..req.agents {
        let mut made_clone = None;
        let mut workspace = None;
        let mut refused = None;
        let result = sup.start_with(|id| {
            let dir = clone_root(req.project_root, &req.manifest.sandbox.name, id)?;
            ignore_clones(req.project_root)?;
            // **Ownership before cleanup.** The directory is created here,
            // exclusively, and only then is it ours to remove. The first
            // version marked it for removal before cloning, so a clone that
            // failed because the path already existed (another fleet's agent
            // of the same ID, in the same repository) deleted that agent's
            // workspace while it ran: measured by adversarial review.
            if let Some(parent) = dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::create_dir(&dir).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!(
                        "{} already exists and is not this start's; left in place: {e}",
                        dir.display()
                    ),
                )
            })?;
            made_clone = Some(dir.clone());
            let ws = clone_workspace(req.project_root, &dir)?;
            workspace = Some(ws.clone());
            prepare(
                provider,
                req.manifest,
                &ws,
                id,
                req.exe,
                req.authorized_key_pem,
                limits.clone(),
                req.view,
            )
            // `prepare` resolves what the manifest says; the deadline is the run's.
            .map(|mut launch| {
                launch.timeout = req.timeout;
                launch.in_repository(&dir)
            })
            .map_err(|e| {
                let msg = e.to_string();
                refused = Some(e);
                io::Error::other(msg)
            })
        });
        match result {
            Ok(id) => started.push(Started {
                id,
                workspace: workspace.expect("set before a successful start"),
                services: ServicesOutcome::None,
                failed: None,
                task: None,
            }),
            Err(e) => {
                // The clone was ours; the supervisor removed its own part.
                if let Some(dir) = made_clone {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return Err(match refused {
                    Some(prepare_error) => prepare_error.into(),
                    None => backend(e),
                });
            }
        }
    }
    let mut declared = Vec::new();
    let mut leaves = Vec::new();
    for agent in &started {
        let record = sup.inspect(&agent.id).map_err(backend)?.record;
        declared.push(record.services);
        leaves.push(record.cgroup);
    }
    // Only what was asked for: a host without io.weight is worth saying
    // so to someone who set an IO weight, and noise to anyone else.
    let degraded = sup
        .degraded()
        .into_iter()
        .filter(|d| match d {
            super::cgroup::Degraded::IoWeight => req.limits.io_weight.is_some(),
        })
        .collect();
    // Every agent is recorded, so the fleet is consistent again: waiting for
    // services reads no fleet state, and must not keep `ls` waiting for up
    // to `READY_BUDGET`.
    drop(sup);
    drop(lock);

    // Readiness is waited for after every agent has started, so N agents'
    // databases initialise at once rather than one after another.
    let deadline = std::time::Instant::now() + READY_BUDGET;
    for ((agent, declared), leaf) in started.iter_mut().zip(&declared).zip(&leaves) {
        let dir = req.state_dir.join("agents").join(&agent.id);
        agent.failed = wait_for_keeper(&dir, leaf, deadline).err();
        if agent.failed.is_none() {
            agent.services = wait_ready(&agent.workspace, &agent.id, declared, deadline);
        }
    }

    // The first task, in each agent that is up: after its hooks and its
    // services, so the task never races its own environment.
    if let Some(command) = &req.task {
        let _lock = self::lock(req.state_dir)?;
        let mut sup = Supervisor::open(
            req.state_dir,
            req.cgroup_root,
            &node_name(&req.manifest.sandbox.name),
            req.exe,
        )
        .map_err(backend)?;
        for agent in started.iter_mut().filter(|a| a.failed.is_none()) {
            match sup.run_task(&agent.id, command) {
                Ok(task) => agent.task = Some(task.id),
                Err(e) => agent.failed = Some(format!("its task did not start: {e}")),
            }
        }
    }
    Ok(UpOutcome {
        started,
        degraded,
        fleet_limits,
        defaulted,
    })
}

/// Run `command` in agent `id` as its next task (`fleet::task`). Refused
/// while its last task runs, or when the agent is not running.
pub fn run(
    fleet: &FleetRef,
    id: &str,
    command: &[String],
) -> Result<super::task::TaskRecord, FleetError> {
    match open_existing(fleet)? {
        (_lock, Some(mut sup)) => sup.run_task(id, command).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ResourceBusy | io::ErrorKind::InvalidInput => {
                FleetError::Config(e.to_string())
            }
            _ => backend(e),
        }),
        (_lock, None) => Err(FleetError::Config(format!(
            "agent {id} is not running: the fleet's cgroup subtree is gone"
        ))),
    }
}

/// `--host-root` keeps the host's root visible and relies on Landlock for
/// what is refused, and **Landlock does not mediate connecting to a unix
/// socket**. So on a host running the Nix daemon every such agent can
/// connect to it, and measured, one did: `nix store add-file --store daemon`
/// from inside a host-root agent added a path to the store every agent
/// shares. `workspace-isolation` says an agent never gets that authority,
/// and under this strategy nothing can withhold it, so the strategy is
/// refused here rather than offered with a hole. The default minimal root
/// has no `/nix/var` in it at all.
fn refuse_host_root_with_a_daemon() -> Result<(), FleetError> {
    let socket = Path::new(crate::provider::NIX_DAEMON_SOCKET);
    if socket.exists() {
        return Err(FleetError::Config(format!(
            "--host-root: this host runs the Nix daemon ({}), and an agent on the host's \
             root can always connect to it, since Landlock does not mediate unix sockets; \
             that is authority over the store every agent shares. This cannot be \
             confined under --host-root at all; drop the flag to use the minimal root, \
             which does not contain the socket",
            socket.display()
        )));
    }
    Ok(())
}

/// Check the host can run an agent at all, before cloning anything
/// (`agent-supervisor`: *Preflight environment validation*).
///
/// **By running one**, not by reading sysctls or a kernel version: a
/// container's seccomp profile, an AppArmor rule on unprivileged user
/// namespaces, `max_user_namespaces`, Docker's `/proc` masking and a
/// missing Landlock each refuse independently, and no readable value
/// predicts all of them (`fleet::netns::probe` follows the same rule). The
/// probe is a real agent running `devcroft --version` on the host root, in
/// its own throwaway node. The helper already names the step that failed;
/// this adds what to do about it.
pub fn preflight(cgroup_root: &Path, exe: &Path) -> Result<(), FleetError> {
    use super::cgroup::FleetNode;
    use super::init::{self, AgentSpec, Stdio};

    // Unique per call, not just per process: two `up`s in one process (a
    // library caller, or parallel tests) would otherwise share the probe
    // leaf and fail each other with EEXIST.
    static PROBES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let node = FleetNode::create(
        cgroup_root,
        &format!("fleet-preflight-{}-{n}", std::process::id()),
    )
    .map_err(|e| FleetError::Backend(format!("preflight: cgroup delegation: {e}")))?;
    let result = (|| {
        let leaf = node
            .create_leaf("probe", &Limits::default())
            .map_err(|e| format!("cgroup delegation: {e}"))?;
        let (manifest, _) =
            crate::config::parse("[sandbox]\nname = \"preflight\"\n\n[env]\nprovider = \"nix\"\n")
                .map_err(|e| e.to_string())?;
        let plan = crate::policy::compile(&manifest)
            .with_keeper_exe_grant(exe.to_string_lossy().into_owned())
            .to_capability_plan();
        let spec = AgentSpec {
            command: vec![exe.to_string_lossy().into_owned(), "--version".into()],
            env: Vec::new(),
            cwd: None,
            hostname: "preflight".into(),
            plan,
            project_root: std::env::temp_dir(),
            relay_port: None,
            view: None,
            timeout_secs: None,
            host_network: false,
        };
        let devnull: std::os::fd::OwnedFd = std::fs::File::create("/dev/null")
            .map_err(|e| e.to_string())?
            .into();
        let stdio = Stdio {
            stdout: Some(devnull),
            stderr: None,
            inherit: Vec::new(),
            lifeline: None,
            report: None,
        };
        let outcome = init::spawn(exe, &leaf, &spec, stdio)
            .map_err(|e| remedy(&e.to_string()))
            .and_then(|agent| match agent.wait() {
                Ok(status) if status.success() => Ok(()),
                Ok(status) => Err(format!("the probe agent exited with {status}")),
                Err(e) => Err(e.to_string()),
            });
        let _ = leaf.kill();
        outcome
    })();
    let _ = node.remove();
    result.map_err(|e| FleetError::Backend(format!("preflight: {e}")))
}

/// What to do about a failed agent step, keyed on the step the helper
/// names (or on `clone3` itself, which fails before there is a helper).
fn remedy(error: &str) -> String {
    let fix = if error.contains("clone3") {
        "unprivileged user namespaces are unavailable: check \
         kernel.unprivileged_userns_clone, user.max_user_namespaces, an AppArmor \
         restriction on unprivileged user namespaces (Ubuntu 23.10+), or a \
         container seccomp profile"
    } else if error.contains("mount a fresh /proc") || error.contains("mounting /proc") {
        "this host masks /proc (Docker's default), so an agent's PID namespace \
         cannot have its own; run the container with \
         `--security-opt systempaths=unconfined`, or run on a host or VM"
    } else if error.contains("Landlock") {
        "Landlock is unavailable: it needs Linux 5.13+ with `landlock` in the \
         LSM list (`cat /sys/kernel/security/lsm`)"
    } else {
        return error.to_owned();
    };
    format!("{error}\n  {fix}")
}

/// Wait until the agent's keeper answers a query on its control socket,
/// which it does only once its hooks have run, as `up` waits for a
/// sandbox's (`lifecycle::keeper_answers`).
///
/// **The init helper's handshake is not this.** It says the keeper was
/// exec'd, not that it restricted itself, ran its hooks and is serving, and
/// `fleet up` used to return on it: with `post_create = "exit 7"` it exited
/// 0, and the agent was Stopped a second later (adversarial review). An
/// agent whose leaf empties first failed to start, with the hook runner's
/// reason from its log when there is one.
fn wait_for_keeper(dir: &Path, leaf: &Path, deadline: std::time::Instant) -> Result<(), String> {
    let socket = dir.join("control.sock");
    let populated = || {
        std::fs::read_to_string(leaf.join("cgroup.events"))
            .map(|e| e.lines().any(|l| l == "populated 1"))
            .unwrap_or(false)
    };
    loop {
        if crate::lifecycle::keeper_answers(&socket) {
            return Ok(());
        }
        if !populated() {
            return Err(
                crate::lifecycle::keeper_failure_reason(&dir.join("keeper.log")).unwrap_or_else(
                    || "the agent exited during startup; see its keeper.log".to_string(),
                ),
            );
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "its keeper did not answer within {}s",
                READY_BUDGET.as_secs()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Poll an agent's service supervisor until its services are ready, one has
/// failed, or `deadline` passes (`service-ports`: *Agent readiness*).
fn wait_ready(
    workspace: &Path,
    id: &str,
    declared: &[String],
    deadline: std::time::Instant,
) -> ServicesOutcome {
    use crate::services::ServiceHealth;
    if declared.is_empty() {
        return ServicesOutcome::None;
    }
    let socket = crate::services::socket_path(workspace, id);
    let mut settled_since: Option<std::time::Instant> = None;
    loop {
        let report = crate::services::reconcile(declared, crate::services::query(&socket));
        let label = |states: &[&crate::services::ServiceState]| {
            states
                .iter()
                .map(|s| (s.name.clone(), s.health.label()))
                .collect::<Vec<_>>()
        };
        let failed: Vec<_> = report
            .states
            .iter()
            .filter(|s| s.health.is_failure() || s.health == ServiceHealth::Skipped)
            .collect();
        if !failed.is_empty() {
            return ServicesOutcome::Failed(label(&failed));
        }
        let done =
            |s: &crate::services::ServiceState| s.is_ready() || s.health == ServiceHealth::Exited;
        if report.supervisor_error.is_none() && report.states.iter().all(done) {
            // A probe that passed is evidence. "Running" alone is not: a
            // service that dies at start is caught running first (measured,
            // `exit 3` read as `Running` on process-compose 1.116.0), and
            // was reported Ready. So a service without a probe must stay up
            // for `SETTLE` first, and a failure meanwhile is reported.
            if report.states.iter().all(|s| s.ready.is_some()) {
                return ServicesOutcome::Ready;
            }
            let now = std::time::Instant::now();
            if now.duration_since(*settled_since.get_or_insert(now)) >= SETTLE {
                return ServicesOutcome::Ready;
            }
        } else {
            settled_since = None;
        }
        if std::time::Instant::now() >= deadline {
            let waiting: Vec<_> = report.states.iter().filter(|s| !done(s)).collect();
            return ServicesOutcome::NotReady(label(&waiting));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Where a fleet is and whose it is: what every command after `up` needs.
pub struct FleetRef<'a> {
    /// `lifecycle::fleet_state_dir` in the CLI.
    pub state_dir: &'a Path,
    pub sandbox_name: &'a str,
    /// The project the command runs in, which must be the fleet's.
    pub project_root: &'a Path,
    /// The devcroft binary.
    pub exe: &'a Path,
}

/// Every agent the fleet has recorded, reconciled against the kernel.
pub fn ls(fleet: &FleetRef) -> Result<Vec<AgentStatus>, FleetError> {
    match open_existing(fleet)? {
        (_lock, Some(mut sup)) => sup.list().map_err(backend),
        (_lock, None) => offline_statuses(fleet.state_dir),
    }
}

/// Stop one agent. Its workspace stays. A fleet whose cgroup subtree is
/// gone has nothing running to stop; its records are already settled.
pub fn stop(fleet: &FleetRef, id: &str) -> Result<(), FleetError> {
    match open_existing(fleet)? {
        (_lock, Some(mut sup)) => sup.stop(id).map_err(not_found_is_config),
        (_lock, None) => offline_status(fleet.state_dir, id).map(drop),
    }
}

/// One agent, reconciled.
pub fn inspect(fleet: &FleetRef, id: &str) -> Result<AgentStatus, FleetError> {
    match open_existing(fleet)? {
        (_lock, Some(mut sup)) => sup.inspect(id).map_err(not_found_is_config),
        (_lock, None) => offline_status(fleet.state_dir, id),
    }
}

/// Every record of a fleet whose cgroup subtree is gone, settled
/// (`supervisor::settle_offline`), with no live counters to report.
fn offline_statuses(state_dir: &Path) -> Result<Vec<AgentStatus>, FleetError> {
    Ok(super::supervisor::settle_offline(state_dir)
        .map_err(backend)?
        .into_iter()
        .map(|record| {
            let dir = state_dir.join("agents").join(&record.id);
            AgentStatus::of(record, &dir, None, None)
        })
        .collect())
}

fn offline_status(state_dir: &Path, id: &str) -> Result<AgentStatus, FleetError> {
    offline_statuses(state_dir)?
        .into_iter()
        .find(|a| a.record.id == id)
        .ok_or_else(|| FleetError::Config(format!("no agent {id}")))
}

/// Remove a stopped agent: its record and its clone. The clone is removed
/// only where `up` makes clones, so a record naming any other path cannot
/// make this delete it, and that is checked **before** the record goes: a
/// record removed first leaves a clone nothing names any more.
pub fn rm(fleet: &FleetRef, id: &str) -> Result<(), FleetError> {
    let (_lock, mut sup) = open_existing(fleet)?;
    let status = match &mut sup {
        Some(sup) => sup.inspect(id).map_err(not_found_is_config)?,
        None => offline_status(fleet.state_dir, id)?,
    };
    let clone = own_clone(
        fleet.project_root,
        fleet.sandbox_name,
        id,
        &status.record.workspace,
    )?;
    match &mut sup {
        Some(sup) => {
            sup.remove(id).map_err(not_found_is_config)?;
        }
        None => {
            super::supervisor::forget_offline(fleet.state_dir, id).map_err(not_found_is_config)?;
        }
    }
    remove_clone(&clone)
}

/// Stop and remove every agent, their clones, the fleet's cgroup node and
/// its state.
pub fn rm_all(fleet: &FleetRef) -> Result<Vec<String>, FleetError> {
    let (lock, mut sup) = open_existing(fleet)?;
    let project_root = fleet.project_root;
    let mut removed = Vec::new();
    let statuses = match &mut sup {
        Some(sup) => sup.list().map_err(backend)?,
        None => offline_statuses(fleet.state_dir)?,
    };
    for status in statuses {
        let id = status.record.id;
        let clone = own_clone(
            project_root,
            fleet.sandbox_name,
            &id,
            &status.record.workspace,
        )?;
        match &mut sup {
            Some(sup) => {
                if status.record.state == super::supervisor::AgentState::Running {
                    sup.stop(&id).map_err(backend)?;
                }
                sup.remove(&id).map_err(backend)?;
            }
            None => {
                super::supervisor::forget_offline(fleet.state_dir, &id).map_err(backend)?;
            }
        }
        remove_clone(&clone)?;
        removed.push(id);
    }
    // A fleet whose subtree is gone has no node left to remove.
    if let Some(sup) = sup {
        sup.remove_node().map_err(backend)?;
    }
    std::fs::remove_dir_all(fleet.state_dir).map_err(backend)?;
    // Released only now: a fleet removed while another command waits must
    // be gone, not half gone, when that command reads it.
    drop(lock);
    // The clones' parent, and the artifact dir above it, only if nothing
    // else is in them: `up` keeps its own artifacts in `.devcroft/` too.
    if let Ok(dir) = fleet_dir(project_root) {
        // This fleet's own directory first, if its clones were all it held.
        let _ = std::fs::remove_dir(dir.join(fleet_tag(fleet.sandbox_name)));
        let only_ignore = std::fs::read_dir(&dir)
            .map(|entries| entries.flatten().all(|e| e.file_name() == ".gitignore"))
            .unwrap_or(false);
        if only_ignore {
            let _ = std::fs::remove_file(dir.join(".gitignore"));
        }
        let _ = std::fs::remove_dir(&dir);
        if let Some(artifacts) = dir.parent() {
            let _ = std::fs::remove_dir(artifacts);
        }
    }
    Ok(removed)
}

/// The repository holding `project_root`.
fn repo_top(project_root: &Path) -> io::Result<PathBuf> {
    let top = Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    if !top.status.success() {
        return Err(io::Error::other(format!(
            "finding the repository of {}: {}",
            project_root.display(),
            String::from_utf8_lossy(&top.stderr).trim()
        )));
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&top.stdout).trim()))
}

/// Where the clones live: `<repo>/.devcroft/fleet`, at the **repository**
/// root rather than under the project. A project in a subdirectory (every
/// sample here) would otherwise have its relative path twice in each
/// workspace path, and a service supervisor's socket inside it came to 123
/// bytes against the OS's 103 (measured on `flox-services-sample`).
fn fleet_dir(project_root: &Path) -> io::Result<PathBuf> {
    Ok(repo_top(project_root)?
        .join(crate::services::ARTIFACT_DIR)
        .join("fleet"))
}

/// The clone root of agent `id`, from its recorded workspace: the
/// `fleet/<fleet>/<id>` directory the workspace sits in. `None` for a
/// workspace that is not inside one, which `up` never makes.
pub fn agent_clone_root(workspace: &Path, id: &str) -> Option<PathBuf> {
    workspace
        .ancestors()
        .find(|a| {
            a.file_name().is_some_and(|n| n == id)
                && a.parent()
                    .and_then(Path::parent)
                    .and_then(|p| p.file_name())
                    .is_some_and(|n| n == "fleet")
        })
        .map(Path::to_path_buf)
}

/// Agent `id`'s clone, in fleet `fleet`'s own directory.
///
/// **Keyed by the fleet, not the ID alone.** Two projects of one monorepo
/// with different sandbox names are two fleets, each with its own `a1`, and
/// their clones used to share `.devcroft/fleet/a1`. The fleet appears as a
/// short digest of its name rather than the name itself: the service
/// supervisor's socket sits under the workspace, and the name would push it
/// past the OS's 103-byte limit for a sample here (116 bytes, measured);
/// six hex characters keep it at 102.
pub fn clone_root(project_root: &Path, fleet: &str, id: &str) -> io::Result<PathBuf> {
    Ok(fleet_dir(project_root)?.join(fleet_tag(fleet)).join(id))
}

/// Six hex characters of FNV-1a over the fleet's name.
fn fleet_tag(fleet: &str) -> String {
    let h = fleet.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{:06x}", h & 0xff_ffff)
}

/// A `.gitignore` of `*` in the clones' directory: it ignores everything
/// there, itself included, so a repository whose own ignores do not cover
/// `.devcroft/` at its root does not list agents' clones as untracked.
fn ignore_clones(project_root: &Path) -> io::Result<()> {
    let dir = fleet_dir(project_root)?;
    std::fs::create_dir_all(&dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        std::fs::write(ignore, "*\n")?;
    }
    Ok(())
}

/// The clone `up` made for agent `id`, if `workspace` is inside it.
fn own_clone(
    project_root: &Path,
    fleet: &str,
    id: &str,
    workspace: &Path,
) -> Result<PathBuf, FleetError> {
    let root = clone_root(project_root, fleet, id).map_err(backend)?;
    if !workspace.starts_with(&root) {
        return Err(FleetError::Config(format!(
            "agent {id}'s workspace {} is not the clone fleet made at {}; left in place",
            workspace.display(),
            root.display()
        )));
    }
    Ok(root)
}

fn remove_clone(root: &Path) -> Result<(), FleetError> {
    match std::fs::remove_dir_all(root) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(backend(e)),
    }
}

fn not_found_is_config(e: io::Error) -> FleetError {
    match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ResourceBusy => FleetError::Config(e.to_string()),
        _ => backend(e),
    }
}

/// The fleet's lock, then its supervisor, for a fleet that must exist and
/// be this project's. The lock is first in the tuple so it is the last
/// thing a caller's `let (_lock, sup)` drops.
/// `None` in place of a supervisor when the fleet's cgroup root no longer
/// exists (after a reboot, or once the systemd unit that delegated it has
/// ended): no agent can be running then, and commands work on the records
/// alone (`supervisor::settle_offline`). Every command used to reopen the
/// supervisor at the recorded root and fail on it, `rm --all` included,
/// which left a fleet that could not be removed (adversarial review).
fn open_existing(fleet: &FleetRef) -> Result<(FleetLock, Option<Supervisor>), FleetError> {
    let lock = lock(fleet.state_dir)?;
    let Some(file) = read_fleet_file(fleet.state_dir)? else {
        return Err(FleetError::Config(format!(
            "no fleet for sandbox '{}'; start one with `devcroft fleet up --agents N`",
            fleet.sandbox_name
        )));
    };
    ensure_same_project(&file, fleet.sandbox_name, fleet.project_root)?;
    if !file.cgroup_root.exists() {
        eprintln!(
            "devcroft fleet: note: this fleet's cgroup subtree {} is gone (a reboot, or \
             its systemd unit ended), so none of its agents can be running; working \
             from its records",
            file.cgroup_root.display()
        );
        return Ok((lock, None));
    }
    let sup = Supervisor::open(
        fleet.state_dir,
        &file.cgroup_root,
        &node_name(fleet.sandbox_name),
        fleet.exe,
    )
    .map_err(backend)?;
    Ok((lock, Some(sup)))
}

fn require_git_repository(project_root: &Path) -> Result<(), FleetError> {
    let ok = Command::new("git")
        .args(["-C"])
        .arg(project_root)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if ok {
        Ok(())
    } else {
        Err(FleetError::Config(format!(
            "{} is not a git repository with a commit; each agent works on its own \
             clone of the project, so fleet needs one",
            project_root.display()
        )))
    }
}

/// What a clone gets once made: no automatic GC, and no push back.
///
/// **Why `--no-hardlinks`: each agent's objects are its own copies.**
/// A `--local` clone hardlinks them, and the last version kept that,
/// measured to share the disk and to survive the source *unlinking*
/// objects (a source pruning everything left a clone whole). That measured
/// the wrong property. A hardlinked pack is one inode in the source and in
/// every clone, so an agent that changes its mode and writes it corrupts
/// the user's repository and every sibling: shown by adversarial review,
/// `git fsck` failing in the source and in another agent's clone. Landlock
/// cannot help, since an agent's own `.git` is rightly writable to it. Disk
/// is the cost, and write independence is the point of a fleet.
///
/// **Pushing is refused**, by a push URL that says why: `origin` is the
/// user's own repository, so a push would land an agent's work there
/// unreviewed. Integration goes the other way: the host fetches from the
/// clone (`fleet inspect` prints the command). Fetching from `origin` is
/// left alone; inside the agent its path is not in the view anyway.
fn settle_clone(dest: &Path) -> io::Result<()> {
    const REFUSAL: &str =
        "/devcroft: agents do not push; fetch from the agent's clone (devcroft fleet inspect)";
    let out = Command::new("git")
        .arg("-C")
        .arg(dest)
        .args(["remote", "set-url", "--push", "origin", REFUSAL])
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "git remote set-url --push in {}: {}",
            dest.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// Clone the repository holding `project_root` into `dest`, and return
/// the project's own directory inside the clone.
///
/// **The project can be a subdirectory of its repository** (every sample
/// here is one). `git clone` always clones the whole repository, so the
/// agent's workspace is the same relative path inside the clone, not the
/// clone's root. Cloning the subdirectory's path and using `dest` as the
/// workspace would put the agent at the repository root, with the wrong
/// manifest or none.
/// A `.gitignore` of `*` in the workspace's `.devcroft/`, so the clone's
/// own git ignores everything devcroft writes there (the agent's home, its
/// policy, its reports), whatever the project ignores. Without it an
/// agent's `git add -A` committed them, unless the project happened to
/// ignore `.devcroft/` itself. `*` covers the file too.
fn ignore_own_files(workspace: &Path) -> io::Result<()> {
    let dir = workspace.join(crate::services::ARTIFACT_DIR);
    std::fs::create_dir_all(&dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        std::fs::write(ignore, "*\n")?;
    }
    Ok(())
}

fn clone_workspace(project_root: &Path, dest: &Path) -> io::Result<PathBuf> {
    let top = repo_top(project_root)?;
    let relative = project_root
        .canonicalize()?
        .strip_prefix(&top)
        .map(Path::to_path_buf)
        .map_err(|_| {
            io::Error::other(format!(
                "{} is not inside its repository {}",
                project_root.display(),
                top.display()
            ))
        })?;

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let out = Command::new("git")
        .args(["clone", "--no-hardlinks", "--quiet"])
        .arg(&top)
        .arg(dest)
        .output()?;
    if out.status.success() {
        settle_clone(dest)?;
        let workspace = dest.join(relative);
        ignore_own_files(&workspace)?;
        Ok(workspace)
    } else {
        Err(io::Error::other(format!(
            "git clone into {}: {}",
            dest.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::remedy;

    #[test]
    fn each_failing_step_gets_its_own_remedy() {
        assert!(remedy("clone3 into /x: Operation not permitted").contains("user namespaces"));
        assert!(
            remedy("fleet init: mount a fresh /proc: EPERM").contains("systempaths=unconfined")
        );
        assert!(remedy("fleet init: apply the Landlock ruleset: x").contains("landlock"));
        // An error nothing recognises is passed through, not dressed up.
        assert_eq!(remedy("something else"), "something else");
    }
}
