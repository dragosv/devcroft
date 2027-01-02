//! Host-side opt-in VM CLI orchestration (`up --vm`, `down`, `rm`, `status`,
//! `logs`, `ps`, `exec`, `shell`, `proxy`, `ssh-config`, and `runtime` grants).
//!
//! Coordinates the Phase 1–4 `crate::vm` primitives against the real `devcroft`
//! CLI without altering native `process`-tier defaults (`meta.json` stays untouched).

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fmt::{self, Write as _};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::IpAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::Rng;
use serde::{Deserialize, Serialize};

use crate::config::{BrokerDecl, is_valid_name};
use crate::lifecycle::{StatePaths, acquire_lifecycle_lock};

use super::authority::{
    CompiledVmAuthority, ExplorationProfileV1, ProjectAuthorityRequest, UserAuthorityGrants,
    compile_effective_authority,
};
use super::contract::{
    CONTRACT_SCHEMA_V1, ComponentHealth, DiskAttachment, ErrorLayer, GuestPhase, GuestTarget,
    HostChannels, HostProcessIdentity, LaunchRecordV1, ResourceBudgets, RuntimeKind,
    StopClassification, VmAdapter, VmHealthBreakdown, VmStateRecordV1,
};
use super::grants::{
    ExistingRuntime, ProjectIdentity, RuntimeGrantStore, RuntimePolicyMode, RuntimeRequest,
    resolve_runtime,
};
use super::launcher::GuestListen;
use super::launcher::{
    HelperArtifactInput, HelperLaunchFileV1, HelperProtection, HelperShare, MAX_SOCKET_PATH_BYTES,
    ProtectedAccess, ShareRole, StoreMode, capture_start_time_ns, prepare_instance_layout,
    spawn_detached_helper, write_private_launch_record,
};
use super::lifecycle::{
    RemovalReport, ShutdownOutcome, VmInstancePaths, VmLifecycleError, VmRollbackPolicy,
    export_retained_vm_disk, guard_new_vm_creation, is_owned_helper_alive, load_vm_state,
    prepare_cold_restart, save_vm_state,
};
use super::manifest::{ArtifactEntry, TrustedArtifactManifestV1, TrustedArtifactsV1};
use super::preparation::CANONICAL_GUEST_WORKSPACE;
use super::proxy_channel::is_forbidden_private_or_local_ip;
use super::qualification::current_host_platform;
use super::sha256::sha256_file_hex;
use super::ssh::VmSshKeyMaterial;
use super::transport::{MAX_CONTROL_LINE, TransportError, VmKeeperClient};

pub const VM_CLI_META_SCHEMA_V1: u32 = 1;
pub const DEFAULT_VM_VCPUS: u8 = 2;
pub const DEFAULT_VM_MEMORY_MIB: u32 = 1024;
pub const PRIVATE_STATE_DISK_BYTES: u64 = 1024 * 1024;
pub const VM_GUEST_EGRESS_PROXY_PORT: u16 = 18080;
/// A guard against a helper that hangs while it hashes the boot artifacts (a
/// store disk is 6 GiB); a helper that fails exits, which is seen at once.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(300);
/// From the start of the VM itself to a guest keeper that answers.
const BOOT_TIMEOUT: Duration = Duration::from_secs(45);
/// What the helper logs once its inputs are verified and it starts the VM.
const HELPER_BOOT_EVENT: &str = "\"event\":\"vmm-build-enter\"";
/// A hook may install dependencies; one that runs longer than this is stuck.
const HOOK_TIMEOUT: Duration = Duration::from_secs(600);
const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmBrokerSessionEntry {
    pub host: String,
    pub env: String,
    pub endpoint_env: String,
    pub placeholder: String,
    pub endpoint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmCliMetadata {
    pub schema: u32,
    pub sandbox_name: String,
    pub project_root: PathBuf,
    pub controller_dir: PathBuf,
    pub instance_dir: PathBuf,
    pub private_disk: PathBuf,
    pub helper_log: PathBuf,
    pub ssh_identity_file: PathBuf,
    pub ssh_known_hosts: PathBuf,
    pub guest_boot_state: u64,
    pub manifest_path: PathBuf,
    pub vcpus: u8,
    pub memory_mib: u32,
    #[serde(default)]
    pub egress_allow: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_process: Option<HostProcessIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_log: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub broker_sessions: Vec<VmBrokerSessionEntry>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub direct_env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disclosed_credentials: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_disk: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_image: Option<PathBuf>,
    /// The host directories shared into this guest at their own paths. Empty
    /// for an instance created before shares, which uses `/workspace`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shares: Vec<HelperShare>,
    /// The provider's environment captured in the preparation VM, as sessions
    /// receive it (HOME and scratch stay the sandbox's own).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_env: BTreeMap<String, String>,
    /// The project's prepared Nix store, mounted read-only at `/nix`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_disk: Option<PathBuf>,
    /// What the prepared environment was resolved from: "nix flake", "devbox".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// Where each base name resolves in the guest, recorded at `up` as native
    /// records it (`docs/base-runtime.md`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provenance: Vec<GuestProvenance>,
    /// The shell sessions and SSH logins use in the guest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    /// The approved manifest this instance started with; `None` when it
    /// started untrusted (`add-manifest-approval`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_manifest_sha256: Option<String>,
    /// Paths in the project share the helper refuses to the guest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protect: Vec<HelperProtection>,
    /// The manifest's hooks have not finished in this VM, so it admits no
    /// session yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hooks_pending: bool,
    /// `post_create` has not succeeded yet, so the next `up` runs it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub post_create_pending: bool,
    /// The loopback TCP ports sessions may use in this VM.
    #[serde(default, skip_serializing_if = "GuestListen::is_empty")]
    pub listen: GuestListen,
    /// Who sessions run as in the guest, uid 1000; `None` for a VM started
    /// before guests had a user, which runs them as root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

/// One base name, one lookup form, and where it resolved in the guest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestProvenance {
    pub name: String,
    /// `by-name`, or the absolute path looked up.
    pub form: String,
    /// `closure:<path>`, `runtime:gen-<N>:<path>`, `image:<path>` or `absent`.
    pub kind: String,
}

/// The guest script that resolves every base name by `PATH` (never a shell
/// builtin) and by absolute path, printing `name<TAB>form<TAB>path<TAB>real`.
fn provenance_probe_script() -> String {
    let mut s = String::from("set +e\n");
    for name in crate::runtime::BASE_NAMES {
        s.push_str(&format!(
            "p=; o=$IFS; IFS=:; for d in $PATH; do if [ -x \"$d/{name}\" ]; then p=\"$d/{name}\"; break; fi; done; IFS=$o; \
             printf '%s\\t%s\\t%s\\t%s\\n' {name} by-name \"$p\" \"$([ -n \"$p\" ] && realpath \"$p\" 2>/dev/null)\"\n"
        ));
        for abs in crate::runtime::absolute_paths(name) {
            s.push_str(&format!(
                "if [ -e {abs} ]; then printf '%s\\t%s\\t%s\\t%s\\n' {name} {abs} {abs} \"$(realpath {abs} 2>/dev/null)\"; \
                 else printf '%s\\t%s\\t\\t\\n' {name} {abs}; fi\n"
            ));
        }
    }
    s
}

/// Classify one probe line as native classifies a resolution.
fn classify_guest_resolution(path: &str, real: &str) -> String {
    if path.is_empty() {
        return "absent (not present)".to_owned();
    }
    if real.starts_with("/nix/store/") || real.starts_with("/nix/artifacts/") {
        return format!("closure:{real}");
    }
    if real == "/guest-runtime" {
        return format!("runtime:gen-{}:{path}", crate::runtime::GENERATION);
    }
    format!("image:{}", if real.is_empty() { path } else { real })
}

fn parse_provenance(raw: &str) -> Vec<GuestProvenance> {
    raw.lines()
        .filter_map(|line| {
            let mut f = line.split('\t');
            let (name, form, path, real) =
                (f.next()?, f.next()?, f.next()?, f.next().unwrap_or(""));
            Some(GuestProvenance {
                name: name.to_owned(),
                form: form.to_owned(),
                kind: classify_guest_resolution(path, real),
            })
        })
        .collect()
}

/// Run the provenance probe in a ready guest; the shell is read from the
/// keeper's environment as the guest resolved it.
fn probe_guest_provenance(
    keeper_socket: &Path,
    cwd: &Path,
) -> Result<(Vec<GuestProvenance>, Option<String>), VmCliError> {
    let script = format!(
        "{}printf 'SHELL\\t%s\\n' \"$SHELL\"\n",
        provenance_probe_script()
    );
    let client = VmKeeperClient::new(keeper_socket, Duration::from_secs(30));
    let mut session = client
        .open_session(crate::keeper::protocol::SpawnRequest {
            cmd: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), script],
            cwd: cwd.to_string_lossy().into_owned(),
            env: BTreeMap::new(),
            unset_env: Vec::new(),
            temp_env: Vec::new(),
            pty: None,
        })
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    session
        .close_stdin()
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    let mut out = Vec::new();
    loop {
        match session
            .read_frame()
            .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?
        {
            crate::keeper::protocol::Frame::Stdout(b) if out.len() < 1 << 20 => {
                out.extend_from_slice(&b)
            }
            crate::keeper::protocol::Frame::Exit(_) => break,
            _ => {}
        }
    }
    let text = String::from_utf8_lossy(&out);
    let shell = text
        .lines()
        .find_map(|l| l.strip_prefix("SHELL\t"))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let records = text
        .lines()
        .filter(|l| !l.starts_with("SHELL\t"))
        .collect::<Vec<_>>()
        .join("\n");
    Ok((parse_provenance(&records), shell))
}

/// One line per provenance kind, for `up` and `status`.
pub fn provenance_summary(records: &[GuestProvenance]) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for r in records.iter().filter(|r| r.form == "by-name") {
        let kind = r.kind.split(':').next().unwrap_or("");
        *counts
            .entry(if kind.starts_with("absent") {
                "absent"
            } else {
                kind
            })
            .or_default() += 1;
    }
    counts
        .iter()
        .map(|(k, n)| format!("{n} {k}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The directories a native sandbox of this project writes, created as native
/// `up` creates them: the project root, `<project>/.devcroft/<name>/home`, and
/// the sandbox's own scratch directory under `/private/tmp/dc-<uid>`.
pub fn native_share_set(
    sandbox_name: &str,
    project_root: &Path,
    state_root: &Path,
) -> Result<Vec<HelperShare>, VmCliError> {
    let workspace =
        fs::canonicalize(project_root).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    let home = crate::services::artifact_dir(&workspace, sandbox_name).join("home");
    fs::create_dir_all(&home)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", home.display())))?;
    let home = fs::canonicalize(&home).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    let temp = crate::runtime::local_temp::start(state_root)
        .map_err(|e| VmCliError::StateIo(format!("sandbox scratch directory: {e}")))?;
    let temp = fs::canonicalize(&temp).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    Ok(vec![
        HelperShare {
            role: ShareRole::Workspace,
            host_path: workspace,
        },
        HelperShare {
            role: ShareRole::Home,
            host_path: home,
        },
        HelperShare {
            role: ShareRole::Temp,
            host_path: temp,
        },
    ])
}

/// What a native sandbox of this checkout keeps from its workload, for the
/// project share: `devcroft.toml` and the checkout identity are hidden, and
/// an untrusted checkout's Git state that the host would execute is read-only
/// (`add-manifest-approval` D9 and D11). `create` makes a missing
/// `.git/hooks/`, as native `up` does; commands that only describe pass false.
pub fn vm_protections(
    project_root: &Path,
    trusted: bool,
    create: bool,
) -> Result<Vec<HelperProtection>, VmCliError> {
    let root = fs::canonicalize(project_root).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    let mut out: Vec<HelperProtection> = crate::trust::manifest_protected_paths(&root)
        .into_iter()
        .map(|path| HelperProtection {
            path,
            access: ProtectedAccess::None,
        })
        .collect();
    if !trusted {
        let git = if create {
            crate::trust::collect_untrusted_git_protections(&root)
        } else {
            crate::trust::preview_untrusted_git_protections(&root)
        }
        .map_err(|e| VmCliError::layered(ErrorLayer::Config, e))?;
        out.extend(git.into_iter().map(|p| HelperProtection {
            path: p.path,
            access: ProtectedAccess::ReadOnly,
        }));
    }
    Ok(out)
}

/// The protections of an existing instance as it recorded them, else those
/// `up --vm` would apply.
pub fn expected_protections(
    sandbox_name: &str,
    project_root: &Path,
    trusted: bool,
) -> Result<Vec<HelperProtection>, VmCliError> {
    match load_vm_instance(sandbox_name)? {
        Some(inst) => Ok(inst.meta.protect),
        None => vm_protections(project_root, trusted, false),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmCliInstance {
    pub meta: VmCliMetadata,
    pub state: VmStateRecordV1,
}

impl VmCliInstance {
    pub fn control_socket(&self) -> PathBuf {
        self.meta.instance_dir.join("control.sock")
    }

    pub fn keeper_socket(&self) -> PathBuf {
        self.meta.instance_dir.join("keeper.sock")
    }

    pub fn ssh_socket(&self) -> PathBuf {
        self.meta.instance_dir.join("ssh.sock")
    }

    pub fn proxy_socket(&self) -> PathBuf {
        self.meta.instance_dir.join("proxy.sock")
    }

    pub fn state_file(&self) -> PathBuf {
        self.meta.controller_dir.join("vm-state.json")
    }

    pub fn instance_paths(&self) -> VmInstancePaths {
        VmInstancePaths {
            controller_dir: self.meta.controller_dir.clone(),
            instance_dir: self.meta.instance_dir.clone(),
            state_file: self.state_file(),
            private_disk: self.meta.private_disk.clone(),
            control_socket: self.control_socket(),
            keeper_socket: self.keeper_socket(),
        }
    }
}

/// Returns the per-session environment variables injected into VM `exec` /
/// `shell` sessions (`[env.vars]`, `[env.forward]`, `[credentials] env`, plus
/// the loopback proxy URLs and brokered credential placeholders/endpoints when
/// the host egress proxy is active).
pub fn vm_session_env(instance: &VmCliInstance) -> BTreeMap<String, String> {
    // The provider's environment is the guest keeper's own (it adopts what
    // preparation captured), so sessions inherit it, PATH included.
    let mut env = instance.meta.direct_env.clone();
    if !instance.meta.egress_allow.is_empty() && instance.meta.proxy_process.is_some() {
        for (k, v) in crate::proxy::client_env(VM_GUEST_EGRESS_PROXY_PORT, "") {
            env.insert(k, v);
        }
        for b in &instance.meta.broker_sessions {
            env.insert(b.endpoint_env.clone(), b.endpoint.clone());
            env.insert(b.env.clone(), b.placeholder.clone());
        }
    }
    env
}

#[derive(Debug, Clone)]
pub struct VmUpOptions {
    pub manifest_path: Option<PathBuf>,
    pub vcpus: u8,
    pub memory_mib: u32,
    pub recreate: bool,
    pub rollback_disabled: bool,
    pub network_default_allow: bool,
    pub egress_allow: Vec<String>,
    pub brokers: Vec<BrokerDecl>,
    pub direct_env_vars: BTreeMap<String, String>,
    pub env_forward: Vec<String>,
    pub direct_credentials: Vec<String>,
    /// SHA-256 of the manifest `devcroft trust` approved for this checkout,
    /// or `None` for an untrusted one. The caller withholds the user's
    /// credentials and brokers in that case.
    pub trusted_manifest_sha256: Option<String>,
    /// The manifest's `[hooks]`; empty under `--skip-hooks`.
    pub hooks: crate::config::Hooks,
    pub listen: GuestListen,
    /// The manifest's `[identity] user`.
    pub user: String,
}

impl Default for VmUpOptions {
    fn default() -> Self {
        Self {
            manifest_path: None,
            vcpus: DEFAULT_VM_VCPUS,
            memory_mib: DEFAULT_VM_MEMORY_MIB,
            recreate: false,
            rollback_disabled: false,
            network_default_allow: false,
            egress_allow: Vec::new(),
            brokers: Vec::new(),
            direct_env_vars: BTreeMap::new(),
            env_forward: Vec::new(),
            direct_credentials: Vec::new(),
            trusted_manifest_sha256: None,
            hooks: crate::config::Hooks::default(),
            listen: GuestListen::default(),
            user: crate::identity::DEFAULT_USER.to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmUpOutcome {
    pub instance: VmCliInstance,
    pub already_up: bool,
    pub restarted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmLiveStatus {
    pub instance: VmCliInstance,
    pub health: VmHealthBreakdown,
    pub uptime_secs: Option<u64>,
    pub session_count: Option<usize>,
    pub guest_state: Option<u64>,
    pub proxy_alive: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveControlReply {
    pub guest_state: u64,
    pub greeting: String,
}

#[derive(Debug)]
pub enum VmCliError {
    StateIo(String),
    Layered { layer: ErrorLayer, message: String },
}

impl VmCliError {
    pub fn exit_code(&self) -> i32 {
        match self {
            VmCliError::StateIo(_) => 1,
            VmCliError::Layered { layer, .. } => i32::from(layer.exit_code()),
        }
    }

    pub(crate) fn layered(layer: ErrorLayer, message: impl Into<String>) -> Self {
        Self::Layered {
            layer,
            message: message.into(),
        }
    }
}

impl fmt::Display for VmCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VmCliError::StateIo(msg) => write!(f, "state: {msg}"),
            VmCliError::Layered { layer, message } => {
                write!(f, "{}: {message}", layer.layer_name())
            }
        }
    }
}

impl std::error::Error for VmCliError {}

impl From<VmLifecycleError> for VmCliError {
    fn from(value: VmLifecycleError) -> Self {
        Self::layered(value.layer(), value.to_string())
    }
}

fn data_dir() -> Result<PathBuf, VmCliError> {
    let home = std::env::var_os("HOME")
        .ok_or_else(|| VmCliError::StateIo("HOME is not set".to_string()))?;
    Ok(PathBuf::from(home).join(".local/share/devcroft"))
}

pub fn vm_controller_dir(sandbox_name: &str) -> Result<PathBuf, VmCliError> {
    if !is_valid_name(sandbox_name) {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            format!("'{sandbox_name}' is not a valid sandbox name ([a-z0-9][a-z0-9-]{{0,31}})"),
        ));
    }
    Ok(data_dir()?.join(sandbox_name).join("vm-ctrl"))
}

fn cli_meta_path(controller_dir: &Path) -> PathBuf {
    controller_dir.join("vm-cli.json")
}

fn vm_state_path(controller_dir: &Path) -> PathBuf {
    controller_dir.join("vm-state.json")
}

fn load_cli_metadata(path: &Path) -> Result<Option<VmCliMetadata>, VmCliError> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(VmCliError::StateIo(format!("{}: {e}", path.display()))),
    };
    let parsed: VmCliMetadata = serde_json::from_slice(&bytes).map_err(|e| {
        VmCliError::layered(ErrorLayer::Config, format!("invalid vm-cli.json: {e}"))
    })?;
    if parsed.schema != VM_CLI_META_SCHEMA_V1 {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            format!("unsupported vm-cli.json schema {}", parsed.schema),
        ));
    }
    Ok(Some(parsed))
}

fn save_cli_metadata(path: &Path, meta: &VmCliMetadata) -> Result<(), VmCliError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| VmCliError::StateIo(e.to_string()))?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
            .map_err(|e| VmCliError::StateIo(e.to_string()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec_pretty(meta).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| VmCliError::StateIo(e.to_string()))?;
        f.write_all(&body)
            .map_err(|e| VmCliError::StateIo(e.to_string()))?;
        f.sync_data()
            .map_err(|e| VmCliError::StateIo(e.to_string()))?;
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
        .map_err(|e| VmCliError::StateIo(e.to_string()))?;
    fs::rename(&tmp, path).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    Ok(())
}

/// Loads VM state + CLI metadata for `sandbox_name` if a VM instance exists.
pub fn load_vm_instance(sandbox_name: &str) -> Result<Option<VmCliInstance>, VmCliError> {
    let ctrl = vm_controller_dir(sandbox_name)?;
    let Some(state) = load_vm_state(&vm_state_path(&ctrl))? else {
        return Ok(None);
    };
    let Some(meta) = load_cli_metadata(&cli_meta_path(&ctrl))? else {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            format!(
                "missing {} alongside {}",
                cli_meta_path(&ctrl).display(),
                vm_state_path(&ctrl).display()
            ),
        ));
    };
    Ok(Some(VmCliInstance { meta, state }))
}

/// Lists all VM instances stored under `~/.local/share/devcroft`.
pub fn list_vm_instances() -> Result<Vec<VmCliInstance>, VmCliError> {
    let root = data_dir()?;
    let entries = match fs::read_dir(&root) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(VmCliError::StateIo(format!("{}: {e}", root.display()))),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_valid_name(&name) {
            continue;
        }
        if let Some(inst) = load_vm_instance(&name)? {
            out.push(inst);
        }
    }
    out.sort_by(|a, b| a.meta.sandbox_name.cmp(&b.meta.sandbox_name));
    Ok(out)
}

/// Resolves `(manifest_file, trusted_root)` from `--vm-manifest`,
/// `DEVCROFT_VM_MANIFEST`, or `~/.local/share/devcroft/vm-artifacts/manifest.json`.
pub fn resolve_vm_manifest_path(flag: Option<&Path>) -> Result<(PathBuf, PathBuf), VmCliError> {
    let raw = if let Some(p) = flag {
        p.to_path_buf()
    } else if let Some(env_p) = std::env::var_os("DEVCROFT_VM_MANIFEST").filter(|v| !v.is_empty()) {
        PathBuf::from(env_p)
    } else {
        data_dir()?.join("vm-artifacts").join("manifest.json")
    };

    let cwd = std::env::current_dir().map_err(|e| VmCliError::StateIo(e.to_string()))?;
    let abs = if raw.is_absolute() {
        raw
    } else {
        cwd.join(raw)
    };
    let manifest_file = if abs.is_dir() {
        abs.join("manifest.json")
    } else {
        abs
    };
    if !manifest_file.is_file() {
        return Err(VmCliError::layered(
            ErrorLayer::Backend,
            format!(
                "trusted VM artifact manifest {} not found; pass `--vm-manifest <path>` or set DEVCROFT_VM_MANIFEST",
                manifest_file.display()
            ),
        ));
    }
    let trusted_root = manifest_file
        .parent()
        .ok_or_else(|| {
            VmCliError::layered(ErrorLayer::Config, "VM manifest path has no parent dir")
        })?
        .to_path_buf();
    Ok((manifest_file, trusted_root))
}

fn choose_instance_dir(controller_dir: &Path) -> Result<PathBuf, VmCliError> {
    if let Some(parent) = controller_dir.parent() {
        fs::create_dir_all(parent).map_err(|e| VmCliError::StateIo(e.to_string()))?;
        let canon_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        let candidate = canon_parent.join("vm-inst");
        if candidate.join("control.sock").as_os_str().len() <= MAX_SOCKET_PATH_BYTES {
            return Ok(candidate);
        }
    }

    // macOS `HOME` or test temp roots can make `<data_dir>/<name>/vm-inst/control.sock`
    // exceed `sun_path` (104 bytes on Darwin). Fall back to a per-uid private directory
    // under `/tmp` whose canonical path (`/private/tmp/dc-vm-<uid>-<hash12>/control.sock`)
    // is always ~54 bytes (`<= 100`).
    let digest = super::sha256::sha256_hex(controller_dir.to_string_lossy().as_bytes());
    let uid = unsafe { libc::geteuid() };
    let tmp_base = fs::canonicalize(Path::new("/tmp")).unwrap_or_else(|_| PathBuf::from("/tmp"));
    let fallback = tmp_base.join(format!("dc-vm-{uid}-{}", &digest[..12]));
    if fallback.join("control.sock").as_os_str().len() > MAX_SOCKET_PATH_BYTES {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            format!(
                "instance socket path {} exceeds {MAX_SOCKET_PATH_BYTES} bytes",
                fallback.join("control.sock").display()
            ),
        ));
    }
    Ok(fallback)
}

pub(crate) fn random_hex(bytes: usize) -> String {
    let mut raw = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut raw);
    let mut out = String::with_capacity(bytes * 2);
    for b in raw {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn parse_guest_state_from_ready(greeting: &str) -> Option<u64> {
    let rest = greeting.strip_prefix("READY ")?;
    for tok in rest.split_whitespace() {
        if let Some(val) = tok.strip_prefix("state=") {
            return val.parse::<u64>().ok();
        }
    }
    None
}

/// Connects to `guest/init.c`'s vsock control channel, reads the initial `READY 1 state=<N>`
/// greeting, and verifies a `PING <nonce>` / `PONG <nonce>` round-trip.
pub fn probe_live_control(
    control_socket: &Path,
    timeout: Duration,
) -> Result<LiveControlReply, TransportError> {
    let mut stream = UnixStream::connect(control_socket)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut greeting = String::new();
    let n = (&mut reader)
        .take((MAX_CONTROL_LINE + 2) as u64)
        .read_line(&mut greeting)?;
    if n == 0 || !greeting.ends_with('\n') {
        return Err(TransportError::ControlProtocol(
            "control socket closed before READY greeting".into(),
        ));
    }
    let greeting_trimmed = greeting.trim_end_matches(['\r', '\n']).to_owned();
    let guest_state = parse_guest_state_from_ready(&greeting_trimmed).ok_or_else(|| {
        TransportError::ControlProtocol(format!("unexpected control greeting `{greeting_trimmed}`"))
    })?;

    let token = random_hex(8);
    let req = format!("PING {token}\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut reply = String::new();
    let rn = reader
        .take((MAX_CONTROL_LINE + 2) as u64)
        .read_line(&mut reply)?;
    if rn == 0 || !reply.ends_with('\n') {
        return Err(TransportError::ControlProtocol(
            "control socket closed before PONG reply".into(),
        ));
    }
    let expected = format!("PONG {token}");
    let reply_trimmed = reply.trim_end_matches(['\r', '\n']);
    if reply_trimmed != expected {
        return Err(TransportError::ControlProtocol(format!(
            "unexpected PING reply `{reply_trimmed}` (expected `{expected}`)"
        )));
    }

    Ok(LiveControlReply {
        guest_state,
        greeting: greeting_trimmed,
    })
}

/// Sends `SHUTDOWN <state> <64-hex-nonce>` to `guest/init.c` and verifies `SYNCED <state> <nonce>`.
pub fn send_live_shutdown(
    control_socket: &Path,
    nonce_64_hex: &str,
    timeout: Duration,
) -> Result<(u64, String), TransportError> {
    let mut stream = UnixStream::connect(control_socket)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut greeting = String::new();
    let n = (&mut reader)
        .take((MAX_CONTROL_LINE + 2) as u64)
        .read_line(&mut greeting)?;
    if n == 0 || !greeting.ends_with('\n') {
        return Err(TransportError::ControlProtocol(
            "control socket closed before READY greeting".into(),
        ));
    }
    let greeting_trimmed = greeting.trim_end_matches(['\r', '\n']);
    let guest_state = parse_guest_state_from_ready(greeting_trimmed).ok_or_else(|| {
        TransportError::ControlProtocol(format!("unexpected control greeting `{greeting_trimmed}`"))
    })?;

    let req = format!("SHUTDOWN {guest_state} {nonce_64_hex}\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut reply = String::new();
    let rn = reader
        .take((MAX_CONTROL_LINE + 2) as u64)
        .read_line(&mut reply)?;
    if rn == 0 || !reply.ends_with('\n') {
        return Err(TransportError::ControlProtocol(
            "control socket closed before SYNCED acknowledgement".into(),
        ));
    }
    let reply_trimmed = reply.trim_end_matches(['\r', '\n']).to_owned();
    let expected = format!("SYNCED {guest_state} {nonce_64_hex}");
    if reply_trimmed != expected {
        return Err(TransportError::ControlProtocol(format!(
            "shutdown rejected or mismatched: got `{reply_trimmed}`, expected `{expected}`"
        )));
    }
    Ok((guest_state, reply_trimmed))
}

pub(crate) fn log_tail(path: &Path, max_lines: usize) -> String {
    let Ok(text) = fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

pub(crate) fn verify_artifact_file(
    label: &str,
    path: &Path,
    expected_sha256: &str,
) -> Result<(PathBuf, String), VmCliError> {
    if !path.is_file() {
        return Err(VmCliError::layered(
            ErrorLayer::Backend,
            format!("trusted VM {label} artifact {} not found", path.display()),
        ));
    }
    let canonical = fs::canonicalize(path).map_err(|e| {
        VmCliError::layered(ErrorLayer::Backend, format!("{}: {e}", path.display()))
    })?;
    let actual = sha256_file_hex(&canonical).map_err(|e| {
        VmCliError::layered(ErrorLayer::Backend, format!("{}: {e}", canonical.display()))
    })?;
    if actual != expected_sha256.to_ascii_lowercase() {
        return Err(VmCliError::layered(
            ErrorLayer::Backend,
            format!(
                "trusted VM {label} artifact {} SHA-256 mismatch (expected {}, got {actual})",
                canonical.display(),
                expected_sha256
            ),
        ));
    }
    Ok((canonical, actual))
}

pub(crate) fn create_zeroed_private_disk(path: &Path, size_bytes: u64) -> Result<(), VmCliError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| VmCliError::StateIo(e.to_string()))?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
            .map_err(|e| VmCliError::StateIo(e.to_string()))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", path.display())))?;
    file.set_len(size_bytes)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", path.display())))?;
    file.sync_data()
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", path.display())))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", path.display())))?;
    Ok(())
}

pub(crate) fn cleanup_stale_sockets(instance_dir: &Path) {
    for sock in ["control.sock", "keeper.sock", "ssh.sock", "proxy.sock"] {
        let p = instance_dir.join(sock);
        if p.symlink_metadata().is_ok() {
            let _ = fs::remove_file(p);
        }
    }
}

/// The guest's egress relay holds one port, so a project can't declare it too.
fn check_vm_listen(listen: &GuestListen, egress_allow: &[String]) -> Result<(), VmCliError> {
    if !egress_allow.is_empty() && listen.ports.contains(&VM_GUEST_EGRESS_PROXY_PORT) {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            format!(
                "network.ports: {VM_GUEST_EGRESS_PROXY_PORT} is the VM's own egress proxy port; declare another port, or drop --vm"
            ),
        ));
    }
    Ok(())
}

pub(super) fn validate_vm_egress_allow(allow: &[String]) -> Result<(), VmCliError> {
    for entry in allow {
        let trimmed = entry.trim();
        let host = trimmed.trim_end_matches('.');
        if host.eq_ignore_ascii_case("localhost")
            || host.to_ascii_lowercase().ends_with(".localhost")
        {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!("network.allow entry `{entry}` targets localhost, which VM egress refuses"),
            ));
        }
        if let Ok(ip) = host.parse::<IpAddr>()
            && is_forbidden_private_or_local_ip(ip)
        {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!(
                    "network.allow entry `{entry}` targets a private or local IP (`{ip}`), which VM egress refuses"
                ),
            ));
        }
    }
    Ok(())
}

fn check_vm_brokers(opts: &VmUpOptions) -> Result<(), VmCliError> {
    if opts.brokers.is_empty() {
        return Ok(());
    }
    let filter = nono::HostFilter::new_strict(&opts.egress_allow);
    for b in &opts.brokers {
        let key = format!("credentials.broker (`{}`)", b.env);
        if !filter.check_host(&b.host, &[]).is_allowed() {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!(
                    "{key}: `{}` is not in this project's `network.allow`; brokering grants no egress of its own, so add the host there",
                    b.host
                ),
            ));
        }
        for name in [&b.env, &b.endpoint_env] {
            if opts.direct_env_vars.contains_key(name) {
                return Err(VmCliError::layered(
                    ErrorLayer::Config,
                    format!(
                        "{key}: `{name}` is also set by this project's `[env.vars]`; remove it from whichever you did not mean"
                    ),
                ));
            }
        }
        if env::var_os(&b.env).is_none() {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!(
                    "{key}: `{}` is not set in this shell, and the proxy reads the real value from it; set it, or remove the entry from your user configuration",
                    b.env
                ),
            ));
        }
    }
    Ok(())
}

/// The one compiled authority a VM instance gets, and what the project asked
/// for that no user grant covers. `up --vm`, `policy --render` and `why` all
/// read this, so what is shown is what is enforced.
#[derive(Debug, Clone)]
pub struct VmAuthorityPlan {
    pub compiled: CompiledVmAuthority,
    pub definition_sha256: String,
    pub granted_egress: Vec<String>,
    pub granted_forward: Vec<String>,
    pub refused_forward: Vec<String>,
}

impl VmAuthorityPlan {
    pub fn refused_egress(&self) -> &[String] {
        &self.compiled.refused_runtime_egress
    }

    /// The refusal `up --vm` prints when anything requested is not granted.
    pub fn refusal(&self) -> Option<String> {
        if self.refused_egress().is_empty() && self.refused_forward.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        if !self.refused_egress().is_empty() {
            parts.push(format!(
                "network.allow hosts {}",
                self.refused_egress().join(", ")
            ));
        }
        if !self.refused_forward.is_empty() {
            parts.push(format!(
                "[env] forward names {}",
                self.refused_forward.join(", ")
            ));
        }
        Some(format!(
            "this project requests {} that you have not granted for VM mode; review them with `devcroft policy --render --vm` and accept them with `devcroft runtime grant`",
            parts.join(" and ")
        ))
    }
}

/// SHA-256 of the project's `devcroft.toml`, the revision a VM grant binds to.
pub fn project_definition_sha256(project_root: &Path) -> Result<String, VmCliError> {
    let path = crate::config::discover(project_root).map_err(|_| {
        VmCliError::layered(
            ErrorLayer::Config,
            format!("no devcroft.toml found from {}", project_root.display()),
        )
    })?;
    let bytes = fs::read(&path)
        .map_err(|e| VmCliError::layered(ErrorLayer::Config, format!("{}: {e}", path.display())))?;
    Ok(super::sha256::sha256_hex(&bytes))
}

/// Compile the VM authority from the project's requests and the user's grants.
pub fn plan_vm_authority(
    project_root: &Path,
    egress_allow: &[String],
    env_forward: &[String],
    direct_credentials: &[String],
    vcpus: u8,
    memory_mib: u32,
) -> Result<VmAuthorityPlan, VmCliError> {
    let store =
        RuntimeGrantStore::load().map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    plan_vm_authority_with(
        &store,
        project_root,
        egress_allow,
        env_forward,
        direct_credentials,
        vcpus,
        memory_mib,
    )
}

fn plan_vm_authority_with(
    store: &RuntimeGrantStore,
    project_root: &Path,
    egress_allow: &[String],
    env_forward: &[String],
    direct_credentials: &[String],
    vcpus: u8,
    memory_mib: u32,
) -> Result<VmAuthorityPlan, VmCliError> {
    let project = ProjectIdentity::from_root(project_root)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    let definition_sha256 = project_definition_sha256(project_root)?;
    let access = store.vm_access(&project, &definition_sha256);
    let req = ProjectAuthorityRequest {
        runtime_egress: egress_allow.to_vec(),
        requested_credentials: direct_credentials.to_vec(),
        ..ProjectAuthorityRequest::default()
    };
    // `[credentials] env` lives in the user's own configuration, so naming a
    // variable there is the user's authorization for it.
    let grants = UserAuthorityGrants {
        project_root: project.as_path().to_path_buf(),
        definition_sha256: definition_sha256.clone(),
        // Preparation reaches the exploration profile's registries (a nix
        // project's preparation VM uses exactly these); no setup phase runs.
        preparation_egress: None,
        setup_egress: Some(Vec::new()),
        runtime_egress: Some(access.egress.clone()),
        authorized_credentials: direct_credentials.to_vec(),
    };
    let budgets = ResourceBudgets {
        vcpus: u32::from(vcpus),
        guest_memory_mib: memory_mib,
        writable_disk_mib: 64,
        log_bytes_cap: 1024 * 1024,
        readiness_timeout_secs: 30,
    };
    let mut compiled = compile_effective_authority(
        &req,
        Some(&grants),
        &ExplorationProfileV1::default_profile(),
        &budgets,
        false,
        current_host_platform(),
    )
    .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    // What the preparation VM of a mise or pixi project also reaches. A lock
    // that can't be read adds nothing here, and `up` refuses it by name.
    let provider = fs::read_to_string(project_root.join("devcroft.toml"))
        .ok()
        .and_then(|text| crate::config::parse(&text).ok())
        .map(|(manifest, _)| manifest.env.provider);
    for host in provider
        .and_then(|p| super::prepare_vm::lock_egress(&p, project_root).ok())
        .unwrap_or_default()
    {
        if !compiled.preparation_egress.iter().any(|g| g.host == host) {
            compiled
                .preparation_egress
                .push(super::authority::EffectiveEgressGrant {
                    host,
                    origin: super::authority::AuthorityOrigin::ProviderLock,
                });
        }
    }
    // Keep the manifest's spelling and order for the proxy allowlist.
    let granted_egress = egress_allow
        .iter()
        .filter(|h| {
            compiled
                .runtime_egress
                .iter()
                .any(|g| g.host == h.to_ascii_lowercase())
        })
        .cloned()
        .collect();
    let (granted_forward, refused_forward) = env_forward
        .iter()
        .cloned()
        .partition(|name| access.forward.contains(name));
    Ok(VmAuthorityPlan {
        compiled,
        definition_sha256,
        granted_egress,
        granted_forward,
        refused_forward,
    })
}

fn validate_and_resolve_direct_env(
    opts: &VmUpOptions,
    granted_forward: &[String],
) -> Result<(BTreeMap<String, String>, Vec<String>), VmCliError> {
    for name in &opts.direct_credentials {
        if opts.direct_env_vars.contains_key(name) {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!(
                    "`{name}` is requested by your `[credentials] env` and also set by this project's `[env.vars]`"
                ),
            ));
        }
        if env::var_os(name).is_none() {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!(
                    "`{name}` is requested by your `[credentials] env` but is not set in this shell; set it, or remove it from your user configuration"
                ),
            ));
        }
    }
    let mut resolved = opts.direct_env_vars.clone();
    let mut disclosed = Vec::new();
    for name in granted_forward {
        if let Ok(val) = env::var(name) {
            resolved.insert(name.clone(), val);
            disclosed.push(name.clone());
        }
    }
    for name in &opts.direct_credentials {
        resolved.insert(name.clone(), env::var(name).unwrap_or_default());
        disclosed.push(name.clone());
    }
    Ok((resolved, disclosed))
}

fn brokers_match_session(recorded: &[VmBrokerSessionEntry], configured: &[BrokerDecl]) -> bool {
    recorded.len() == configured.len()
        && recorded
            .iter()
            .zip(configured.iter())
            .all(|(r, c)| r.host == c.host && r.env == c.env && r.endpoint_env == c.endpoint_env)
}

pub(crate) fn terminate_owned_helper_group(id: &HostProcessIdentity, grace: Duration) {
    if !is_owned_helper_alive(id) {
        return;
    }
    let pid = id.pid as libc::pid_t;
    unsafe {
        libc::kill(-pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + grace;
    while is_owned_helper_alive(id) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    if is_owned_helper_alive(id) {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        let kill_deadline = Instant::now() + Duration::from_millis(500);
        while is_owned_helper_alive(id) && Instant::now() < kill_deadline {
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The helper and proxy an `up` has started. Until `up` has recorded them, an
/// error must stop them: nothing else could find them to do it.
#[derive(Default)]
struct StartedProcesses(Vec<HostProcessIdentity>);

impl StartedProcesses {
    fn recorded(&mut self) {
        self.0.clear();
    }
}

impl Drop for StartedProcesses {
    fn drop(&mut self) {
        for id in self.0.iter().rev() {
            terminate_owned_helper_group(id, Duration::from_secs(1));
        }
    }
}

/// Whether a test that is about the VM itself runs a `flox` project that has no
/// Flox environment on the bundle's toolchain. A default build has no such path.
fn uses_bundle_toolchain(provider: &str, project_root: &Path) -> bool {
    #[cfg(feature = "test-support")]
    {
        provider == "flox"
            && !project_root.join(".flox").exists()
            && std::env::var_os("DEVCROFT_TEST_VM_BUNDLE_TOOLCHAIN").is_some_and(|v| v == "1")
    }
    #[cfg(not(feature = "test-support"))]
    {
        let _ = (provider, project_root);
        false
    }
}

/// How long to wait for a VM. Hashing the boot artifacts takes as long as the
/// disk and the machine's load make it, so the boot limit starts only when the
/// helper reports that it is done.
pub(super) struct ReadyLimit {
    log: PathBuf,
    /// The log is appended to, so an earlier boot's events come before this.
    offset: u64,
    deadline: Instant,
    booting: bool,
}

impl ReadyLimit {
    /// Call before the helper starts writing to `log`.
    pub(super) fn before_spawn(log: &Path) -> Self {
        Self {
            log: log.to_path_buf(),
            offset: fs::metadata(log).map_or(0, |m| m.len()),
            deadline: Instant::now() + VERIFY_TIMEOUT,
            booting: false,
        }
    }

    /// The phase that ran out of time, if one did.
    pub(super) fn exceeded(&mut self) -> Option<&'static str> {
        if !self.booting && self.boot_started() {
            self.booting = true;
            self.deadline = Instant::now() + BOOT_TIMEOUT;
        }
        (Instant::now() >= self.deadline).then_some(if self.booting {
            "booting"
        } else {
            "verifying the boot artifacts"
        })
    }

    fn boot_started(&self) -> bool {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let mut new = Vec::new();
        fs::File::open(&self.log)
            .and_then(|mut f| {
                f.seek(SeekFrom::Start(self.offset))?;
                f.read_to_end(&mut new)
            })
            .is_ok()
            && String::from_utf8_lossy(&new).contains(HELPER_BOOT_EVENT)
    }
}

/// Where hook output goes; `logs` shows it.
fn hooks_log_path(controller_dir: &Path) -> PathBuf {
    controller_dir.join("hooks.log")
}

/// Run one manifest hook in the guest as a session of its own, with a session's
/// environment, in the project root. Its output goes to the hooks log.
fn run_guest_hook(
    instance: &VmCliInstance,
    cwd: &Path,
    name: &'static str,
    cmd: &str,
) -> Result<(), VmCliError> {
    use crate::keeper::protocol::{Frame, SpawnRequest};
    use std::io::Write as _;
    let failed = |detail: String| {
        VmCliError::layered(
            ErrorLayer::Keeper,
            format!(
                "{}; its output is in `devcroft logs`",
                crate::lifecycle::HookError::Failed { name, detail }
            ),
        )
    };
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(hooks_log_path(&instance.meta.controller_dir))
        .map_err(|e| VmCliError::StateIo(format!("hooks log: {e}")))?;
    let io = |e: std::io::Error| VmCliError::StateIo(format!("hooks log: {e}"));
    writeln!(log, "[hook {name}] $ {cmd}").map_err(io)?;
    let started = Instant::now();
    let mut session = VmKeeperClient::new(instance.keeper_socket(), HOOK_TIMEOUT)
        .open_session(SpawnRequest {
            cmd: instance
                .meta
                .shell
                .clone()
                .unwrap_or_else(|| "/bin/sh".to_owned()),
            args: vec!["-c".to_owned(), cmd.to_owned()],
            cwd: cwd.to_string_lossy().into_owned(),
            env: vm_session_env(instance),
            unset_env: Vec::new(),
            temp_env: Vec::new(),
            pty: None,
        })
        .map_err(|e| failed(e.to_string()))?;
    session.close_stdin().map_err(|e| failed(e.to_string()))?;
    let status = loop {
        if started.elapsed() > HOOK_TIMEOUT {
            return Err(failed(format!(
                "still running after {}s",
                HOOK_TIMEOUT.as_secs()
            )));
        }
        match session.read_frame().map_err(|e| failed(e.to_string()))? {
            Frame::Stdout(b) | Frame::Stderr(b) => log.write_all(&b).map_err(io)?,
            Frame::Exit(status) => break status,
            _ => {}
        }
    };
    match (status.signal, status.code) {
        (None, Some(0)) => Ok(()),
        (Some(signal), _) => Err(failed(format!("killed by signal {signal}"))),
        (None, Some(code)) => Err(failed(format!("exited with status {code}"))),
        (None, None) => Err(failed("exited with unknown status".to_owned())),
    }
}

/// Brings up or cold-restarts an opt-in VM sandbox on a qualified host.
pub fn up_vm_instance(
    sandbox_name: &str,
    project_root: &Path,
    provider: &str,
    opts: &VmUpOptions,
) -> Result<VmUpOutcome, VmCliError> {
    if !(1..=8).contains(&opts.vcpus) || !(128..=4096).contains(&opts.memory_mib) {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            "VM resources require --vm-vcpus in 1..=8 and --vm-memory in 128..=4096 MiB",
        ));
    }
    if opts.network_default_allow {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            "VM sandboxes do not allow unrestricted `network.default = \"allow\"`; use `network.default = \"deny\"` with explicit `network.allow` hosts via the host egress proxy",
        ));
    }
    validate_vm_egress_allow(&opts.egress_allow)?;
    check_vm_listen(&opts.listen, &opts.egress_allow)?;
    let plan = plan_vm_authority(
        project_root,
        &opts.egress_allow,
        &opts.env_forward,
        &opts.direct_credentials,
        opts.vcpus,
        opts.memory_mib,
    )?;
    if let Some(refusal) = plan.refusal() {
        return Err(VmCliError::layered(ErrorLayer::Config, refusal));
    }
    // From here the proxy, brokers and session environment use the compiled
    // authority, never the manifest's lists directly.
    let opts = &VmUpOptions {
        egress_allow: plan.granted_egress.clone(),
        ..opts.clone()
    };
    let (resolved_direct_env, disclosed_credentials) =
        validate_and_resolve_direct_env(opts, &plan.granted_forward)?;
    check_vm_brokers(opts)?;

    let state_paths = StatePaths::new(sandbox_name)
        .map_err(|e| VmCliError::layered(ErrorLayer::Config, e.to_string()))?;
    let project = ProjectIdentity::from_root(project_root)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    let grants =
        RuntimeGrantStore::load().map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;

    let ctrl_dir = vm_controller_dir(sandbox_name)?;
    let existing_vm = load_vm_instance(sandbox_name)?;
    let native_meta_exists = state_paths.meta.is_file() && existing_vm.is_none();
    if native_meta_exists {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            format!(
                "sandbox '{sandbox_name}' already exists as a native process-tier instance; run `devcroft rm {sandbox_name}` or use `--name` before starting a VM instance"
            ),
        ));
    }

    if let Some(old) = existing_vm.as_ref()
        && old.meta.shares.is_empty()
        && !opts.recreate
    {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            format!(
                "VM sandbox '{sandbox_name}' was created before VM mode shared the project into the guest, and its files are on a private workspace disk; run `devcroft runtime export-disk {sandbox_name} --out <path>` for anything left on it, then `devcroft up --vm --recreate`"
            ),
        ));
    }

    let existing_runtime = existing_vm
        .as_ref()
        .map(|inst| match inst.state.runtime_kind {
            RuntimeKind::Native => ExistingRuntime::Native,
            RuntimeKind::Vm { target, adapter } => ExistingRuntime::Vm { target, adapter },
        });

    guard_new_vm_creation(
        VmRollbackPolicy {
            creation_disabled: opts.rollback_disabled,
        },
        existing_runtime,
    )?;

    let decision = resolve_runtime(&RuntimeRequest {
        project: &project,
        provider,
        existing_instance: existing_runtime,
        explicit_vm_opt_in: true,
        policy_mode: RuntimePolicyMode::OptInVm,
        grants: &grants,
        host: current_host_platform(),
        stdin_is_terminal: false,
    })
    .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;

    let (guest_target, vm_adapter) = match decision.runtime {
        RuntimeKind::Vm { target, adapter } => (target, adapter),
        RuntimeKind::Native => {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!(
                    "sandbox '{sandbox_name}' is already bound to the native runtime; cannot switch to VM"
                ),
            ));
        }
    };

    let bundle_toolchain = uses_bundle_toolchain(provider, project_root);
    if !bundle_toolchain {
        super::prepare_vm::check_provider(provider, project_root, guest_target)?;
    }

    let _lock = acquire_lifecycle_lock(&state_paths.lifecycle_lock)
        .map_err(|e| VmCliError::StateIo(format!("acquiring lifecycle lock: {e}")))?;

    // Again under the lock: another `up` may have finished while this waited.
    let existing_vm = load_vm_instance(sandbox_name)?;

    // Check if an existing VM instance is already healthy with matching egress/env config.
    if let Some(existing) = existing_vm.clone() {
        let helper_alive = existing
            .state
            .host_process
            .as_ref()
            .is_some_and(is_owned_helper_alive);
        let proxy_ok = if opts.egress_allow.is_empty() {
            existing.meta.egress_allow.is_empty()
        } else {
            existing.meta.egress_allow == opts.egress_allow
                && existing
                    .meta
                    .proxy_process
                    .as_ref()
                    .is_some_and(is_owned_helper_alive)
        };
        let same_env = brokers_match_session(&existing.meta.broker_sessions, &opts.brokers)
            && existing.meta.direct_env == resolved_direct_env
            && existing.meta.listen == opts.listen
            && existing.meta.user.as_ref() == Some(&opts.user)
            && existing.meta.disclosed_credentials == disclosed_credentials
            // An instance that started approved stops being reusable once
            // that approval is gone; an untrusted one stays as it is.
            && (existing.meta.trusted_manifest_sha256.is_none()
                || existing.meta.trusted_manifest_sha256 == opts.trusted_manifest_sha256);
        // An `up` that was interrupted in its hooks is not up.
        if helper_alive && proxy_ok && same_env && !existing.meta.hooks_pending && !opts.recreate {
            let live_ctrl = probe_live_control(&existing.control_socket(), CONTROL_IO_TIMEOUT);
            let live_keeper =
                VmKeeperClient::new(existing.keeper_socket(), CONTROL_IO_TIMEOUT).query();
            if live_ctrl.is_ok() && live_keeper.is_ok() {
                return Ok(VmUpOutcome {
                    instance: existing,
                    already_up: true,
                    restarted: false,
                });
            }
        }
    }

    // Resolve and strictly verify trusted artifacts BEFORE creating/restarting instance disks.
    let (manifest_path, trusted_root) = resolve_vm_manifest_path(opts.manifest_path.as_deref())?;
    let manifest_text = fs::read_to_string(&manifest_path).map_err(|e| {
        VmCliError::layered(
            ErrorLayer::Backend,
            format!("{}: {e}", manifest_path.display()),
        )
    })?;
    let artifact_manifest = TrustedArtifactManifestV1::from_json_str(&manifest_text)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    artifact_manifest
        .check_controller_compatible(env!("CARGO_PKG_VERSION"))
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    let packaged = artifact_manifest
        .packaged_layout(&trusted_root, project.as_path())
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;

    let (helper_path, _) = verify_artifact_file(
        "helper",
        &packaged.helper,
        &artifact_manifest.artifacts.helper.sha256,
    )?;
    let (kernel_path, kernel_sha) = verify_artifact_file(
        "kernel",
        &packaged.kernel,
        &artifact_manifest.artifacts.kernel.sha256,
    )?;
    let (initramfs_path, initramfs_sha) = verify_artifact_file(
        "initramfs",
        &packaged.initramfs,
        &artifact_manifest.artifacts.initramfs.sha256,
    )?;
    let (runtime_path, runtime_sha) = verify_artifact_file(
        "runtime_image",
        &packaged.runtime_image,
        &artifact_manifest.artifacts.runtime_image.sha256,
    )?;
    let protect = vm_protections(project_root, opts.trusted_manifest_sha256.is_some(), true)?;
    // Preparation copies the flake's tracked files into the store, the
    // manifest among them, so there it is read-only instead of hidden.
    let prep_protect: Vec<HelperProtection> = protect
        .iter()
        .map(|p| HelperProtection {
            path: p.path.clone(),
            access: ProtectedAccess::ReadOnly,
        })
        .collect();
    // The project's environment is prepared from its own definition in a
    // preparation VM; the bundle's workload image is not its toolchain.
    let prepared = if let Some(prepared_provider) =
        super::prepare_vm::PreparedProvider::from_name(provider).filter(|_| !bundle_toolchain)
    {
        let (Some(seed_entry), Some(seed_path)) = (
            &artifact_manifest.artifacts.store_seed,
            &packaged.store_seed,
        ) else {
            return Err(VmCliError::layered(
                ErrorLayer::Provider,
                format!(
                    "this VM bundle has no store seed, so a {provider} environment cannot be prepared; install one with `devcroft runtime install-local --prep-image <path> --store-seed <path>`"
                ),
            ));
        };
        let prep_started = Instant::now();
        let workspace =
            fs::canonicalize(project_root).map_err(|e| VmCliError::StateIo(e.to_string()))?;
        let store = super::prepare_vm::prepare_nix_store(&super::prepare_vm::NixPreparation {
            provider: prepared_provider,
            sandbox_name,
            project_root: &workspace,
            home: &crate::services::artifact_dir(&workspace, sandbox_name).join("home"),
            temp: &crate::runtime::local_temp::path(&state_paths.root),
            controller_dir: &ctrl_dir,
            helper: &helper_path,
            kernel: HelperArtifactInput {
                path: kernel_path.clone(),
                sha256: kernel_sha.clone(),
            },
            initramfs: HelperArtifactInput {
                path: initramfs_path.clone(),
                sha256: initramfs_sha.clone(),
            },
            runtime: HelperArtifactInput {
                path: runtime_path.clone(),
                sha256: runtime_sha.clone(),
            },
            preparation_image: HelperArtifactInput {
                path: packaged.preparation_image.clone(),
                sha256: artifact_manifest.artifacts.preparation_image.sha256.clone(),
            },
            store_seed: seed_path,
            store_seed_sha256: &seed_entry.sha256,
            protect: &prep_protect,
        })?;
        println!(
            "devcroft: environment: {}, store {} ({} in {:.1}s)",
            prepared_provider.definition(),
            &store.recipe[..16],
            if store.reused { "reused" } else { "prepared" },
            prep_started.elapsed().as_secs_f64()
        );
        if provider == "flox"
            && let Some(warning) = crate::provider::flox::profile_warning(project_root)
        {
            eprintln!("devcroft: warning: {warning}");
        }
        // One warning for what the native tier would also have run.
        let hook = super::prepare_vm::skipped_scripts(prepared_provider, project_root)?;
        let services = (!store.services.is_empty())
            .then(|| format!("the {provider} services ({})", store.services.join(", ")));
        let missing: Vec<String> = hook
            .map(str::to_owned)
            .into_iter()
            .chain(services)
            .collect();
        if !missing.is_empty() {
            eprintln!(
                "devcroft: warning: VM mode does not run {} yet; start what you need with `devcroft exec`",
                missing.join(" or ")
            );
        }
        Some(store)
    } else {
        None
    };
    // The project is shared into the guest, so a bundle's `data_seed` (the
    // private workspace disk the copy model used) is no longer attached.
    let (workload_path, workload_sha) = match &prepared {
        Some(store) => (Some(store.disk.clone()), Some(store.sha256.clone())),
        None => match (&artifact_manifest.artifacts.workload, &packaged.workload) {
            (Some(w_entry), Some(w_path)) => {
                let (w_canon, w_sha) = verify_artifact_file("workload", w_path, &w_entry.sha256)?;
                (Some(w_canon), Some(w_sha))
            }
            _ => (None, None),
        },
    };

    let boot_sha_input = match &workload_sha {
        Some(w_sha) => format!("{kernel_sha}:{initramfs_sha}:{runtime_sha}:{w_sha}"),
        None => format!("{kernel_sha}:{initramfs_sha}:{runtime_sha}"),
    };
    let boot_artifact_sha256 = super::sha256::sha256_hex(boot_sha_input.as_bytes());
    let private_disk_id = format!("vm-state-{sandbox_name}");

    if opts.recreate
        && let Some(existing) = existing_vm.as_ref()
    {
        if existing
            .state
            .host_process
            .as_ref()
            .is_some_and(is_owned_helper_alive)
            || existing
                .meta
                .proxy_process
                .as_ref()
                .is_some_and(is_owned_helper_alive)
        {
            down_vm_instance_inner(existing)?;
        }
        let _ = fs::remove_file(&existing.meta.private_disk);
        if let Some(ws) = &existing.meta.workspace_disk {
            let _ = fs::remove_file(ws);
        }
        let _ = fs::remove_file(existing.state_file());
        let _ = fs::remove_file(cli_meta_path(&existing.meta.controller_dir));
    }

    let (
        instance_dir,
        private_disk,
        workspace_disk,
        next_generation,
        ssh_identity_file,
        ssh_known_hosts,
        restarted,
    ) = if !opts.recreate
        && let Some(existing) = load_vm_instance(sandbox_name)?
    {
        // Clean dead/stale helper or proxy sockets before cold restart.
        if existing
            .state
            .host_process
            .as_ref()
            .is_some_and(is_owned_helper_alive)
            || existing
                .meta
                .proxy_process
                .as_ref()
                .is_some_and(is_owned_helper_alive)
        {
            down_vm_instance_inner(&existing)?;
        }
        let plan = prepare_cold_restart(
            &existing.instance_paths(),
            guest_target,
            vm_adapter,
            &private_disk_id,
        )?;
        cleanup_stale_sockets(&existing.meta.instance_dir);
        let canonical_disk = fs::canonicalize(&plan.preserved_private_disk)
            .map_err(|e| VmCliError::StateIo(e.to_string()))?;
        let preserved_workspace: Option<PathBuf> = None;
        (
            existing.meta.instance_dir,
            canonical_disk,
            preserved_workspace,
            plan.next_generation,
            existing.meta.ssh_identity_file,
            existing.meta.ssh_known_hosts,
            true,
        )
    } else {
        let inst_dir = choose_instance_dir(&ctrl_dir)?;
        if inst_dir.exists() {
            cleanup_stale_sockets(&inst_dir);
        }
        let endpoints = prepare_instance_layout(&ctrl_dir, &inst_dir)
            .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
        let disk_path = endpoints.instance_dir.join("state.img");
        create_zeroed_private_disk(&disk_path, PRIVATE_STATE_DISK_BYTES)?;
        let instance_id_hex = random_hex(16);
        let ssh_keys = VmSshKeyMaterial::generate(
            &endpoints.controller_dir,
            &format!("{sandbox_name}.devcroft"),
            &instance_id_hex,
        )
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
        ssh_keys
            .bootstrap_seed
            .write_to_disk(&disk_path)
            .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
        let canonical_disk =
            fs::canonicalize(&disk_path).map_err(|e| VmCliError::StateIo(e.to_string()))?;
        let seeded_workspace: Option<PathBuf> = None;
        (
            endpoints.instance_dir,
            canonical_disk,
            seeded_workspace,
            1u64,
            ssh_keys.client_private_key,
            ssh_keys.known_hosts,
            false,
        )
    };

    cleanup_stale_sockets(&instance_dir);
    let endpoints = prepare_instance_layout(&ctrl_dir, &instance_dir)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;

    let (proxy_proc, proxy_log, broker_sessions, launch_proxy_socket) =
        if opts.egress_allow.is_empty() {
            (None, None, Vec::new(), None)
        } else {
            let exe = env::current_exe().map_err(|e| {
                VmCliError::layered(
                    ErrorLayer::Backend,
                    format!("resolving current devcroft binary for egress proxy: {e}"),
                )
            })?;
            let proxy_socket = endpoints.instance_dir.join("proxy.sock");
            let proxy_log_path = endpoints.controller_dir.join("proxy.log");
            let routes: Vec<crate::proxy::BrokerRoute> = opts
                .brokers
                .iter()
                .enumerate()
                .map(|(i, b)| crate::proxy::BrokerRoute {
                    prefix: crate::proxy::broker_prefix(i),
                    host: b.host.clone(),
                    header: b.header.clone(),
                    env: b.env.clone(),
                    placeholder: b.placeholder.clone(),
                    tls_ca: None,
                    value: env::var(&b.env).unwrap_or_default(),
                })
                .collect();
            let spawned = crate::proxy::spawn_at(
                &exe,
                &proxy_socket,
                &proxy_log_path,
                &opts.egress_allow,
                &routes,
                |_| Ok(()),
            );
            drop(routes);
            let (proxy_pid, _tcp_port, token) = spawned.map_err(|e| {
                VmCliError::layered(
                    ErrorLayer::Backend,
                    format!("starting host egress proxy: {e}"),
                )
            })?;
            let token = zeroize::Zeroizing::new(token);
            let start_time_ns = capture_start_time_ns(proxy_pid as u32).unwrap_or_else(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0)
            });
            let proxy_id = HostProcessIdentity {
                pid: proxy_pid as u32,
                start_time_ns,
            };
            let mut sessions = Vec::with_capacity(opts.brokers.len());
            for (i, b) in opts.brokers.iter().enumerate() {
                let prefix = crate::proxy::broker_prefix(i);
                let endpoint = crate::proxy::broker_endpoint(VM_GUEST_EGRESS_PROXY_PORT, &prefix);
                let Some(placeholder) =
                    crate::proxy::broker_phantom(&token, b.placeholder.as_deref())
                else {
                    terminate_owned_helper_group(&proxy_id, Duration::from_secs(1));
                    cleanup_stale_sockets(&endpoints.instance_dir);
                    return Err(VmCliError::layered(
                        ErrorLayer::Config,
                        format!(
                            "credentials.broker: `{}`'s placeholder does not render",
                            b.env
                        ),
                    ));
                };
                sessions.push(VmBrokerSessionEntry {
                    host: b.host.clone(),
                    env: b.env.clone(),
                    endpoint_env: b.endpoint_env.clone(),
                    placeholder,
                    endpoint,
                });
            }
            (
                Some(proxy_id),
                Some(proxy_log_path),
                sessions,
                Some(proxy_socket),
            )
        };

    let mut started = StartedProcesses::default();
    started.0.extend(proxy_proc.clone());

    let shares = native_share_set(sandbox_name, project_root, &state_paths.root)?;
    let launch = HelperLaunchFileV1 {
        schema: 1,
        kernel: HelperArtifactInput {
            path: kernel_path,
            sha256: kernel_sha,
        },
        initramfs: HelperArtifactInput {
            path: initramfs_path,
            sha256: initramfs_sha,
        },
        runtime: HelperArtifactInput {
            path: runtime_path,
            sha256: runtime_sha,
        },
        workload: match (&workload_path, &workload_sha) {
            (Some(path), Some(sha)) => Some(HelperArtifactInput {
                path: path.clone(),
                sha256: sha.clone(),
            }),
            _ => None,
        },
        data: workspace_disk.clone(),
        state: private_disk.clone(),
        instance_dir: endpoints.instance_dir.clone(),
        proxy_socket: launch_proxy_socket,
        shares: shares.clone(),
        protect: protect.clone(),
        store: prepared.as_ref().map(|_| StoreMode::Run),
        listen: opts.listen.clone(),
        user: Some(opts.user.clone()),
        vcpus: opts.vcpus,
        memory_mib: opts.memory_mib,
    };
    let launch_path = match write_private_launch_record(
        &endpoints.controller_dir,
        &endpoints.instance_dir,
        "launch.json",
        &launch,
    ) {
        Ok(p) => p,
        Err(e) => {
            if let Some(proxy_id) = proxy_proc.as_ref() {
                terminate_owned_helper_group(proxy_id, Duration::from_secs(1));
            }
            cleanup_stale_sockets(&endpoints.instance_dir);
            return Err(VmCliError::layered(e.layer(), e.to_string()));
        }
    };

    let helper_log = endpoints.controller_dir.join("helper.log");
    let mut limit = ReadyLimit::before_spawn(&helper_log);
    let host_proc = match spawn_detached_helper(
        &helper_path,
        &[OsStr::new("run"), launch_path.as_os_str()],
        &helper_log,
    ) {
        Ok(proc_id) => proc_id,
        Err(e) => {
            if let Some(proxy_id) = proxy_proc.as_ref() {
                terminate_owned_helper_group(proxy_id, Duration::from_secs(1));
            }
            cleanup_stale_sockets(&endpoints.instance_dir);
            return Err(VmCliError::layered(e.layer(), e.to_string()));
        }
    };

    started.0.push(host_proc.clone());

    let observed_guest_state = loop {
        if !is_owned_helper_alive(&host_proc) {
            if let Some(proxy_id) = proxy_proc.as_ref() {
                terminate_owned_helper_group(proxy_id, Duration::from_secs(1));
            }
            cleanup_stale_sockets(&endpoints.instance_dir);
            let tail = log_tail(&helper_log, 20);
            return Err(VmCliError::layered(
                ErrorLayer::Backend,
                if tail.is_empty() {
                    "VM helper exited before readiness handshake completed".to_string()
                } else {
                    format!("VM helper exited before readiness:\n{tail}")
                },
            ));
        }
        if let Ok(ctrl_reply) = probe_live_control(&endpoints.control_socket, CONTROL_IO_TIMEOUT)
            && VmKeeperClient::new(&endpoints.keeper_socket, CONTROL_IO_TIMEOUT)
                .query()
                .is_ok()
        {
            break ctrl_reply.guest_state;
        }
        if let Some(phase) = limit.exceeded() {
            terminate_owned_helper_group(&host_proc, Duration::from_secs(1));
            if let Some(proxy_id) = proxy_proc.as_ref() {
                terminate_owned_helper_group(proxy_id, Duration::from_secs(1));
            }
            cleanup_stale_sockets(&endpoints.instance_dir);
            let tail = log_tail(&helper_log, 20);
            return Err(VmCliError::layered(
                ErrorLayer::Keeper,
                if tail.is_empty() {
                    format!(
                        "timed out waiting for VM readiness on {}, while {phase}",
                        endpoints.control_socket.display()
                    )
                } else {
                    format!("timed out waiting for VM readiness, while {phase}:\n{tail}")
                },
            ));
        }
        thread::sleep(Duration::from_millis(50));
    };

    let state = VmStateRecordV1 {
        schema: CONTRACT_SCHEMA_V1,
        runtime_kind: RuntimeKind::Vm {
            target: guest_target,
            adapter: vm_adapter,
        },
        selection_source: decision.selected_by,
        instance_generation: next_generation,
        host_process: Some(host_proc),
        private_disk_id,
        boot_artifact_sha256,
        health: VmHealthBreakdown {
            helper: ComponentHealth::Healthy,
            transport: ComponentHealth::Healthy,
            keeper: ComponentHealth::Healthy,
            environment_fresh: true,
            services: ComponentHealth::Stopped,
        },
        last_stop: None,
    };

    // Where every base name resolves in this guest, as native records it.
    let probe_cwd = shares
        .iter()
        .find(|s| s.role == ShareRole::Workspace)
        .map(|s| s.host_path.clone())
        .unwrap_or_else(|| PathBuf::from(CANONICAL_GUEST_WORKSPACE));
    let (provenance, guest_shell) = probe_guest_provenance(&endpoints.keeper_socket, &probe_cwd)?;
    // `post_create` belongs to the create: once, or again when the `up` that
    // owed it did not get past it.
    let post_create = opts.hooks.post_create.as_deref().filter(|_| {
        !restarted
            || existing_vm
                .as_ref()
                .is_some_and(|vm| vm.meta.post_create_pending)
    });
    let hooks: Vec<(&'static str, &str)> = post_create
        .map(|cmd| ("post_create", cmd))
        .into_iter()
        .chain(opts.hooks.post_start.as_deref().map(|c| ("post_start", c)))
        .collect();
    let cli_meta = VmCliMetadata {
        schema: VM_CLI_META_SCHEMA_V1,
        sandbox_name: sandbox_name.to_owned(),
        project_root: project.as_path().to_path_buf(),
        controller_dir: endpoints.controller_dir.clone(),
        instance_dir: endpoints.instance_dir,
        private_disk,
        helper_log,
        ssh_identity_file,
        ssh_known_hosts,
        guest_boot_state: observed_guest_state,
        manifest_path: fs::canonicalize(&manifest_path).unwrap_or(manifest_path),
        vcpus: opts.vcpus,
        memory_mib: opts.memory_mib,
        egress_allow: opts.egress_allow.clone(),
        proxy_process: proxy_proc,
        proxy_log,
        broker_sessions,
        direct_env: resolved_direct_env,
        disclosed_credentials,
        workspace_disk,
        workload_image: workload_path,
        shares,
        provider_env: prepared
            .as_ref()
            .map(|s| super::prepare_vm::session_provider_env(&s.env))
            .unwrap_or_default(),
        store_disk: prepared.as_ref().map(|s| s.disk.clone()),
        environment: super::prepare_vm::PreparedProvider::from_name(provider)
            .filter(|_| !bundle_toolchain)
            .map(|p| p.definition().to_owned()),
        provenance,
        shell: guest_shell,
        trusted_manifest_sha256: opts.trusted_manifest_sha256.clone(),
        protect,
        hooks_pending: !hooks.is_empty(),
        post_create_pending: post_create.is_some(),
        listen: opts.listen.clone(),
        user: Some(opts.user.clone()),
    };

    save_vm_state(&vm_state_path(&endpoints.controller_dir), &state)?;
    save_cli_metadata(&cli_meta_path(&endpoints.controller_dir), &cli_meta)?;
    started.recorded();

    // Recorded before its hooks run, so an interrupted `up` leaves a VM that
    // `down` can find. Sessions are refused until the hooks are done.
    let mut instance = VmCliInstance {
        meta: cli_meta,
        state,
    };
    if !hooks.is_empty() {
        let meta_path = cli_meta_path(&instance.meta.controller_dir);
        // As the native log, this one covers one start.
        let _ = fs::remove_file(hooks_log_path(&instance.meta.controller_dir));
        for (name, cmd) in &hooks {
            println!("devcroft: running hook `{name}`...");
            if let Err(e) = run_guest_hook(&instance, &probe_cwd, name, cmd) {
                down_vm_instance_inner(&instance)?;
                return Err(e);
            }
            if *name == "post_create" {
                instance.meta.post_create_pending = false;
                save_cli_metadata(&meta_path, &instance.meta)?;
            }
        }
        instance.meta.hooks_pending = false;
        save_cli_metadata(&meta_path, &instance.meta)?;
    }

    Ok(VmUpOutcome {
        instance,
        already_up: false,
        restarted,
    })
}

/// Probes live helper, control channel, and guest keeper independently.
pub fn status_vm_instance(sandbox_name: &str) -> Result<VmLiveStatus, VmCliError> {
    let instance = load_vm_instance(sandbox_name)?.ok_or_else(|| {
        VmCliError::layered(
            ErrorLayer::Config,
            format!("VM sandbox '{sandbox_name}' not found"),
        )
    })?;

    let helper = match &instance.state.host_process {
        Some(id) if is_owned_helper_alive(id) => ComponentHealth::Healthy,
        _ => ComponentHealth::Stopped,
    };

    let (transport, guest_state) =
        match probe_live_control(&instance.control_socket(), CONTROL_IO_TIMEOUT) {
            Ok(reply) => (ComponentHealth::Healthy, Some(reply.guest_state)),
            Err(TransportError::ControlProtocol(_)) if helper == ComponentHealth::Healthy => {
                (ComponentHealth::Unhealthy, None)
            }
            Err(_) => (ComponentHealth::Stopped, None),
        };

    let (keeper, uptime_secs, session_count) =
        match VmKeeperClient::new(instance.keeper_socket(), CONTROL_IO_TIMEOUT).query() {
            Ok(res) => (
                ComponentHealth::Healthy,
                Some(res.uptime_secs),
                Some(res.sessions.len()),
            ),
            Err(_) if helper == ComponentHealth::Healthy => {
                (ComponentHealth::Unhealthy, None, None)
            }
            Err(_) => (ComponentHealth::Stopped, None, None),
        };

    let proxy_alive = if instance.meta.egress_allow.is_empty() {
        None
    } else {
        Some(
            instance
                .meta
                .proxy_process
                .as_ref()
                .is_some_and(is_owned_helper_alive),
        )
    };

    let health = VmHealthBreakdown {
        helper,
        transport,
        keeper,
        environment_fresh: instance.state.health.environment_fresh,
        services: instance.state.health.services,
    };

    Ok(VmLiveStatus {
        instance,
        health,
        uptime_secs,
        session_count,
        guest_state,
        proxy_alive,
    })
}

fn down_vm_instance_inner(instance: &VmCliInstance) -> Result<ShutdownOutcome, VmCliError> {
    let paths = instance.instance_paths();
    let mut state = instance.state.clone();
    let helper_alive = state
        .host_process
        .as_ref()
        .is_some_and(is_owned_helper_alive);

    let mut orderly = false;
    let mut control_reply = None;

    if helper_alive || paths.control_socket.exists() {
        let nonce = random_hex(32);
        if let Ok((_guest_state, reply)) =
            send_live_shutdown(&paths.control_socket, &nonce, SHUTDOWN_WAIT_TIMEOUT)
        {
            orderly = true;
            control_reply = Some(reply);
        }
    }

    if let Some(id) = state.host_process.clone()
        && is_owned_helper_alive(&id)
    {
        if orderly {
            let deadline = Instant::now() + SHUTDOWN_WAIT_TIMEOUT;
            while is_owned_helper_alive(&id) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            if is_owned_helper_alive(&id) {
                orderly = false;
                terminate_owned_helper_group(&id, Duration::from_secs(2));
            }
        } else {
            terminate_owned_helper_group(&id, Duration::from_secs(2));
        }
    }

    if let Some(proxy_id) = instance.meta.proxy_process.as_ref()
        && is_owned_helper_alive(proxy_id)
    {
        terminate_owned_helper_group(proxy_id, Duration::from_secs(2));
    }

    let classification = if orderly {
        StopClassification::Orderly
    } else if state.host_process.is_some() {
        StopClassification::ForcedStop
    } else {
        state.last_stop.unwrap_or(StopClassification::Orderly)
    };

    cleanup_stale_sockets(&paths.instance_dir);
    state.last_stop = Some(classification);
    state.host_process = None;
    state.health.helper = ComponentHealth::Stopped;
    state.health.transport = ComponentHealth::Stopped;
    state.health.keeper = ComponentHealth::Stopped;
    state.health.services = ComponentHealth::Stopped;
    save_vm_state(&paths.state_file, &state)?;
    let meta_path = cli_meta_path(&paths.controller_dir);
    if let Some(mut meta) = load_cli_metadata(&meta_path)?
        && meta.proxy_process.is_some()
    {
        meta.proxy_process = None;
        save_cli_metadata(&meta_path, &meta)?;
    }

    Ok(ShutdownOutcome {
        classification,
        private_disk_retained: paths.private_disk.is_file(),
        control_reply,
    })
}

/// Gracefully quiesces and powers off a running VM instance while retaining its
/// private disk for cold restart or rollback export.
pub fn down_vm_instance(sandbox_name: &str) -> Result<ShutdownOutcome, VmCliError> {
    let state_paths = StatePaths::new(sandbox_name)
        .map_err(|e| VmCliError::layered(ErrorLayer::Config, e.to_string()))?;
    let _lock = acquire_lifecycle_lock(&state_paths.lifecycle_lock)
        .map_err(|e| VmCliError::StateIo(format!("acquiring lifecycle lock: {e}")))?;

    let instance = load_vm_instance(sandbox_name)?.ok_or_else(|| {
        VmCliError::layered(
            ErrorLayer::Config,
            format!("VM sandbox '{sandbox_name}' not found"),
        )
    })?;
    let outcome = down_vm_instance_inner(&instance)?;
    // As native `down`: the scratch directory is emptied, and kept.
    crate::runtime::local_temp::clean(&state_paths.root, false)
        .map_err(|e| VmCliError::StateIo(format!("sandbox scratch directory: {e}")))?;
    Ok(outcome)
}

/// Stops (if still running) and removes only the owned directories/files of a VM instance.
pub fn rm_vm_instance(sandbox_name: &str) -> Result<RemovalReport, VmCliError> {
    let state_paths = StatePaths::new(sandbox_name)
        .map_err(|e| VmCliError::layered(ErrorLayer::Config, e.to_string()))?;
    let _lock = acquire_lifecycle_lock(&state_paths.lifecycle_lock)
        .map_err(|e| VmCliError::StateIo(format!("acquiring lifecycle lock: {e}")))?;

    let instance = load_vm_instance(sandbox_name)?.ok_or_else(|| {
        VmCliError::layered(
            ErrorLayer::Config,
            format!("VM sandbox '{sandbox_name}' not found"),
        )
    })?;
    if instance
        .state
        .host_process
        .as_ref()
        .is_some_and(is_owned_helper_alive)
        || instance
            .meta
            .proxy_process
            .as_ref()
            .is_some_and(is_owned_helper_alive)
    {
        down_vm_instance_inner(&instance)?;
    }

    super::prepare_vm::remove_preparation_leftovers(&instance.instance_paths().controller_dir);
    let project = ProjectIdentity::from_root(&instance.meta.project_root)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    let report = super::lifecycle::remove_owned_instance(
        &instance.instance_paths(),
        sandbox_name,
        &project,
        None,
    )?;

    // As native `rm`: the scratch directory goes, and so does the sandbox's
    // own `.devcroft/<name>` (its HOME), never the project's files. The shared
    // `.devcroft` parent goes only once it is empty.
    crate::runtime::local_temp::clean(&state_paths.root, true)
        .map_err(|e| VmCliError::StateIo(format!("sandbox scratch directory: {e}")))?;
    let artifacts = crate::services::artifact_dir(&instance.meta.project_root, sandbox_name);
    match fs::remove_dir_all(&artifacts) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(VmCliError::StateIo(format!("{}: {e}", artifacts.display()))),
    }
    let _ = fs::remove_dir(
        instance
            .meta
            .project_root
            .join(crate::services::ARTIFACT_DIR),
    );
    if state_paths.root.is_dir() {
        let _ = fs::remove_dir(&state_paths.root);
    }
    Ok(report)
}

/// Returns captured helper/guest logs for a VM instance.
pub fn logs_vm_instance(
    sandbox_name: &str,
    tail_lines: Option<usize>,
) -> Result<String, VmCliError> {
    let instance = load_vm_instance(sandbox_name)?.ok_or_else(|| {
        VmCliError::layered(
            ErrorLayer::Config,
            format!("VM sandbox '{sandbox_name}' not found"),
        )
    })?;
    let mut contents = fs::read_to_string(&instance.meta.helper_log)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", instance.meta.helper_log.display())))?;
    if let Ok(hooks) = fs::read(hooks_log_path(&instance.meta.controller_dir)) {
        contents.push_str("\n--- hooks ---\n");
        contents.push_str(&String::from_utf8_lossy(&hooks));
    }
    if let Some(proxy_log) = &instance.meta.proxy_log
        && let Ok(proxy_contents) = fs::read_to_string(proxy_log)
    {
        contents.push_str("\n--- egress proxy ---\n");
        contents.push_str(&proxy_contents);
    }
    match tail_lines {
        None => Ok(contents),
        Some(n) => {
            let lines: Vec<&str> = contents.lines().collect();
            let start = lines.len().saturating_sub(n);
            let mut out = lines[start..].join("\n");
            if !out.is_empty() {
                out.push('\n');
            }
            Ok(out)
        }
    }
}

/// Exports the retained private disk of a stopped VM instance with SHA-256 verification.
pub fn export_vm_disk(sandbox_name: &str, destination: &Path) -> Result<u64, VmCliError> {
    let instance = load_vm_instance(sandbox_name)?.ok_or_else(|| {
        VmCliError::layered(
            ErrorLayer::Config,
            format!("VM sandbox '{sandbox_name}' not found"),
        )
    })?;
    let abs_dest = if destination.is_absolute() {
        destination.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| VmCliError::StateIo(e.to_string()))?
            .join(destination)
    };
    Ok(export_retained_vm_disk(
        &instance.instance_paths(),
        &abs_dest,
    )?)
}

/// Upserts a per-VM managed SSH block in `~/.ssh/config`, preserving user rules
/// and the native `Host *.devcroft` wildcard block.
pub fn write_vm_ssh_config_section(
    config_path: &Path,
    sandbox_name: &str,
    block: &str,
) -> io::Result<()> {
    let begin = format!("# >>> devcroft-vm {sandbox_name} — do not edit >>>");
    let end = format!("# <<< devcroft-vm {sandbox_name} — do not edit <<<");
    let existing = fs::read_to_string(config_path).unwrap_or_default();
    let wrapped = format!("{begin}\n{block}{end}\n");

    let updated = match (existing.find(&begin), existing.find(&end)) {
        (Some(start), Some(stop)) if start < stop => {
            let stop = stop + end.len();
            let mut out = String::with_capacity(existing.len() + wrapped.len());
            out.push_str(&existing[..start]);
            out.push_str(&wrapped);
            let rest = existing[stop..]
                .strip_prefix('\n')
                .unwrap_or(&existing[stop..]);
            out.push_str(rest);
            out
        }
        _ => {
            let mut out = existing;
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&wrapped);
            out
        }
    };

    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(config_path, updated)?;
    fs::set_permissions(config_path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// Maps a host working directory into the canonical guest workspace (`/workspace`).
/// The guest directory a session starts in. With shares, a directory inside one
/// of them is the same path in the guest, as native starts in the host working
/// directory; anything else starts at the project root.
pub fn map_guest_cwd(meta: &VmCliMetadata, host_cwd: &Path) -> String {
    if meta.shares.is_empty() {
        return CANONICAL_GUEST_WORKSPACE.to_string();
    }
    let cwd = fs::canonicalize(host_cwd).unwrap_or_else(|_| host_cwd.to_path_buf());
    if meta.shares.iter().any(|s| cwd.starts_with(&s.host_path)) {
        return cwd.to_string_lossy().into_owned();
    }
    meta.shares
        .iter()
        .find(|s| s.role == ShareRole::Workspace)
        .map(|s| s.host_path.to_string_lossy().into_owned())
        .unwrap_or_else(|| CANONICAL_GUEST_WORKSPACE.to_string())
}

/// Formats current UNIX epoch seconds as a deterministic timestamp string for grants.
pub fn current_grant_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallLocalVmBundleRequest {
    pub helper: PathBuf,
    pub kernel: PathBuf,
    pub initramfs: PathBuf,
    pub runtime_image: PathBuf,
    pub workload: Option<PathBuf>,
    pub data_seed: Option<PathBuf>,
    /// The preparation image (pinned Nix bootstrap and CA bundle); a
    /// placeholder when absent, which leaves VM preparation unavailable.
    pub preparation_image: Option<PathBuf>,
    /// The empty ext4 filesystem a project's Nix store is prepared into.
    pub store_seed: Option<PathBuf>,
    pub version: String,
    pub out_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledVmBundleSummary {
    pub manifest_path: PathBuf,
    pub bundle_dir: PathBuf,
    pub manifest_version: String,
    pub target: GuestTarget,
    pub has_workload: bool,
}

fn validate_bundle_version(version: &str) -> Result<(), VmCliError> {
    if version.is_empty()
        || version.len() > 64
        || version == "."
        || version == ".."
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            format!(
                "invalid VM bundle version `{version}` (expected 1..=64 ASCII alphanumeric/._- characters)"
            ),
        ));
    }
    Ok(())
}

pub(crate) fn copy_regular_artifact(
    label: &str,
    src: &Path,
    dest: &Path,
    mode: u32,
) -> Result<(), VmCliError> {
    let canonical = fs::canonicalize(src).map_err(|e| {
        VmCliError::layered(
            ErrorLayer::Backend,
            format!("VM {label} {}: {e}", src.display()),
        )
    })?;
    if !canonical.is_file() {
        return Err(VmCliError::layered(
            ErrorLayer::Backend,
            format!("VM {label} {} is not a regular file", canonical.display()),
        ));
    }
    if dest.symlink_metadata().is_ok() {
        let _ = fs::remove_file(dest);
    }
    fs::copy(&canonical, dest).map_err(|e| {
        VmCliError::StateIo(format!(
            "copying VM {label} {} -> {}: {e}",
            canonical.display(),
            dest.display()
        ))
    })?;
    fs::set_permissions(dest, fs::Permissions::from_mode(mode))
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", dest.display())))?;
    Ok(())
}

fn artifact_entry_for_file(rel: &str, path: &Path) -> Result<ArtifactEntry, VmCliError> {
    let sha256 = sha256_file_hex(path)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", path.display())))?;
    let size_bytes = fs::metadata(path)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", path.display())))?
        .len();
    Ok(ArtifactEntry {
        relative_path: rel.to_owned(),
        sha256,
        size_bytes,
        license_id: "Apache-2.0".to_owned(),
        source_url: "https://releases.devcroft.invalid/local".to_owned(),
    })
}

/// Copies a verified set of local microVM artifacts (helper, kernel, initramfs,
/// runtime image) into user-owned storage (`~/.local/share/devcroft/vm-artifacts`)
/// and writes a self-checked `manifest.json` so `devcroft up --vm` works without
/// `--vm-manifest`.
pub fn install_local_vm_bundle(
    req: &InstallLocalVmBundleRequest,
) -> Result<InstalledVmBundleSummary, VmCliError> {
    validate_bundle_version(&req.version)?;
    if req.data_seed.is_some() && req.workload.is_none() {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            "`--data-seed` requires `--workload`",
        ));
    }
    let out_dir = match &req.out_dir {
        Some(p) => p.clone(),
        None => data_dir()?.join("vm-artifacts"),
    };
    fs::create_dir_all(&out_dir).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    fs::set_permissions(&out_dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| VmCliError::StateIo(e.to_string()))?;

    let bundle_dir = out_dir.join(&req.version);
    fs::create_dir_all(&bundle_dir).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    fs::set_permissions(&bundle_dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| VmCliError::StateIo(e.to_string()))?;

    let helper_dest = bundle_dir.join("devcroft-vm-helper");
    let kernel_dest = bundle_dir.join("Image");
    let initramfs_dest = bundle_dir.join("initramfs.cpio");
    let runtime_dest = bundle_dir.join("runtime.img");
    let prep_dest = bundle_dir.join("prep.img");
    let licenses_dest = bundle_dir.join("LICENSES.txt");

    copy_regular_artifact("helper", &req.helper, &helper_dest, 0o755)?;
    copy_regular_artifact("kernel", &req.kernel, &kernel_dest, 0o644)?;
    copy_regular_artifact("initramfs", &req.initramfs, &initramfs_dest, 0o644)?;
    copy_regular_artifact("runtime_image", &req.runtime_image, &runtime_dest, 0o644)?;
    let workload_entry = match &req.workload {
        Some(w_src) => {
            let w_dest = bundle_dir.join("toolchain.img");
            copy_regular_artifact("workload", w_src, &w_dest, 0o644)?;
            Some(artifact_entry_for_file("toolchain.img", &w_dest)?)
        }
        None => None,
    };
    let data_seed_entry = match &req.data_seed {
        Some(d_src) => {
            let d_dest = bundle_dir.join("data.seed.img");
            copy_regular_artifact("data_seed", d_src, &d_dest, 0o644)?;
            Some(artifact_entry_for_file("data.seed.img", &d_dest)?)
        }
        None => None,
    };
    match &req.preparation_image {
        Some(src) => copy_regular_artifact("preparation_image", src, &prep_dest, 0o644)?,
        None => fs::write(&prep_dest, b"devcroft-local-prep-placeholder\n")
            .map_err(|e| VmCliError::StateIo(format!("{}: {e}", prep_dest.display())))?,
    }
    let store_seed_entry = match &req.store_seed {
        Some(src) => {
            let dest = bundle_dir.join("store.seed.img");
            copy_regular_artifact("store_seed", src, &dest, 0o644)?;
            Some(artifact_entry_for_file("store.seed.img", &dest)?)
        }
        None => None,
    };
    fs::write(&licenses_dest, b"Apache-2.0 GPL-2.0-only\n")
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", licenses_dest.display())))?;

    let manifest = TrustedArtifactManifestV1 {
        schema: CONTRACT_SCHEMA_V1,
        manifest_version: req.version.clone(),
        min_compatible_controller: "0.0.1".to_owned(),
        max_compatible_controller: "9.9.9".to_owned(),
        publisher_key_id: "local-install".to_owned(),
        signature_ed25519: "a".repeat(128),
        target: GuestTarget::LinuxArm64,
        artifacts: TrustedArtifactsV1 {
            helper: artifact_entry_for_file("devcroft-vm-helper", &helper_dest)?,
            kernel: artifact_entry_for_file("Image", &kernel_dest)?,
            initramfs: artifact_entry_for_file("initramfs.cpio", &initramfs_dest)?,
            runtime_image: artifact_entry_for_file("runtime.img", &runtime_dest)?,
            preparation_image: artifact_entry_for_file("prep.img", &prep_dest)?,
            license_inventory: artifact_entry_for_file("LICENSES.txt", &licenses_dest)?,
            workload: workload_entry,
            data_seed: data_seed_entry,
            store_seed: store_seed_entry,
        },
    };

    let manifest_path = out_dir.join("manifest.json");
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&manifest_path)
            .map_err(|e| VmCliError::StateIo(format!("{}: {e}", manifest_path.display())))?;
        f.write_all(&manifest_bytes)
            .and_then(|_| f.sync_all())
            .map_err(|e| VmCliError::StateIo(format!("{}: {e}", manifest_path.display())))?;
    }
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600))
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", manifest_path.display())))?;

    let text = fs::read_to_string(&manifest_path)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", manifest_path.display())))?;
    let verified = TrustedArtifactManifestV1::from_json_str(&text)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    verified
        .check_controller_compatible(env!("CARGO_PKG_VERSION"))
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;

    Ok(InstalledVmBundleSummary {
        manifest_path,
        bundle_dir,
        manifest_version: verified.manifest_version,
        target: verified.target,
        has_workload: verified.artifacts.workload.is_some(),
    })
}

/// Inspects `~/.local/share/devcroft/vm-artifacts/manifest.json` if present.
pub fn inspect_default_vm_bundle() -> Result<Option<InstalledVmBundleSummary>, VmCliError> {
    let out_dir = data_dir()?.join("vm-artifacts");
    let manifest_path = out_dir.join("manifest.json");
    if !manifest_path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&manifest_path)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", manifest_path.display())))?;
    let parsed = TrustedArtifactManifestV1::from_json_str(&text)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    Ok(Some(InstalledVmBundleSummary {
        manifest_path,
        bundle_dir: out_dir.join(&parsed.manifest_version),
        manifest_version: parsed.manifest_version,
        target: parsed.target,
        has_workload: parsed.artifacts.workload.is_some(),
    }))
}

/// Renders the VM runtime authority, egress routes, and credential brokering
/// plan for `devcroft policy --render --vm` without exposing any secret values.
#[allow(clippy::too_many_arguments)]
pub fn render_vm_policy_plan(
    sandbox_name: &str,
    project_root: &Path,
    network_default_allow: bool,
    egress_allow: &[String],
    env_forward: &[String],
    brokers: &[BrokerDecl],
    direct_credentials: &[String],
    vcpus: u8,
    memory_mib: u32,
    trusted: bool,
    policy: &crate::policy::CompiledPolicy,
    user: &str,
) -> Result<String, VmCliError> {
    if network_default_allow {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            "VM sandboxes do not allow unrestricted `network.default = \"allow\"`; use `network.default = \"deny\"` with explicit `network.allow` hosts via the host egress proxy",
        ));
    }
    validate_vm_egress_allow(egress_allow)?;
    check_vm_listen(&GuestListen::from_policy(policy), egress_allow)?;
    let plan = plan_vm_authority(
        project_root,
        egress_allow,
        env_forward,
        direct_credentials,
        vcpus,
        memory_mib,
    )?;
    let compiled = &plan.compiled;
    let budgets = compiled.budgets.clone();
    let egress_allow = &plan.granted_egress[..];

    let existing = load_vm_instance(sandbox_name)?;
    let generation = existing
        .as_ref()
        .map_or(1, |inst| inst.state.instance_generation);
    let boot_sha = existing.as_ref().map_or_else(
        || "pending".to_owned(),
        |inst| inst.state.boot_artifact_sha256.clone(),
    );
    let mut preview_disks = vec![
        DiskAttachment {
            id: "runtime".to_owned(),
            path: "<bundle>/runtime.img".to_owned(),
            read_only: true,
            sha256: None,
        },
        DiskAttachment {
            id: format!("vm-state-{sandbox_name}"),
            path: format!("~/.local/share/devcroft/{sandbox_name}/vm-inst/state.img"),
            read_only: false,
            sha256: None,
        },
    ];
    if let Some(inst) = existing.as_ref() {
        if let Some(w) = &inst.meta.workload_image {
            preview_disks.push(DiskAttachment {
                id: "workload".to_owned(),
                path: w.display().to_string(),
                read_only: true,
                sha256: None,
            });
        }
        if let Some(ws) = &inst.meta.workspace_disk {
            preview_disks.push(DiskAttachment {
                id: "workspace".to_owned(),
                path: ws.display().to_string(),
                read_only: false,
                sha256: None,
            });
        }
    }
    let launch_preview = LaunchRecordV1 {
        schema: CONTRACT_SCHEMA_V1,
        instance_generation: generation,
        target: GuestTarget::LinuxArm64,
        adapter: VmAdapter::Libkrun,
        phase: GuestPhase::Runtime,
        boot_artifact_sha256: boot_sha,
        required_capabilities: vec!["com.apple.security.hypervisor".to_owned()],
        disks: preview_disks,
        channels: HostChannels {
            control_socket: "control.sock (vsock:1024)".to_owned(),
            keeper_socket: "keeper.sock (vsock:1025)".to_owned(),
            ssh_socket: "ssh.sock (vsock:1026)".to_owned(),
            proxy_socket: (!egress_allow.is_empty())
                .then(|| "proxy.sock (vsock:1027 -> 127.0.0.1:18080)".to_owned()),
            allow_nic: false,
            allow_tsi: false,
        },
        resources: budgets,
    };

    let mut out = compiled.render_plan(&launch_preview);
    let _ = writeln!(
        out,
        "  definition: devcroft.toml sha256={}",
        plan.definition_sha256
    );
    for p in expected_protections(sandbox_name, project_root, trusted)? {
        let what = match p.access {
            ProtectedAccess::None => "hidden",
            ProtectedAccess::ReadOnly => "read-only",
        };
        let _ = writeln!(out, "  {what}: {} (origin: baseline)", p.path.display());
    }
    let _ = writeln!(
        out,
        "  identity: {user} (uid {id}, gid {id}) in the guest; files in the shared directories are yours on the host",
        id = crate::identity::INSIDE_ID
    );
    for file in GUEST_IDENTITY_FILES {
        let _ = writeln!(out, "  guest-file: {file} (read; origin: identity)");
    }
    for port in &policy.network_ports {
        let _ = writeln!(
            out,
            "  listen-port: {} (guest loopback; origin: {})",
            port.value, port.origin
        );
    }
    if policy.network_loopback_any {
        let _ = writeln!(
            out,
            "  listen-port: any (guest loopback; origin: manifest:network.loopback)"
        );
    }
    for name in &plan.granted_forward {
        let _ = writeln!(out, "  env-forward: {name} (origin: user:grant)");
    }
    for name in &plan.refused_forward {
        let _ = writeln!(
            out,
            "  env-forward: {name} (origin: project:request, not granted; refused)"
        );
    }
    if let Some(refusal) = plan.refusal() {
        let _ = writeln!(out, "  refused: {refusal}");
    }
    if egress_allow.is_empty() {
        let _ = writeln!(out, "  egress-proxy: offline (network.allow is empty)");
    } else {
        let _ = writeln!(
            out,
            "  egress-proxy: guest 127.0.0.1:{VM_GUEST_EGRESS_PROXY_PORT} -> vsock:1027 -> host proxy.sock -> nono-proxy (allow: {})",
            egress_allow.join(", ")
        );
    }
    for (i, b) in brokers.iter().enumerate() {
        let prefix = crate::proxy::broker_prefix(i);
        let endpoint = crate::proxy::broker_endpoint(VM_GUEST_EGRESS_PROXY_PORT, &prefix);
        let _ = writeln!(
            out,
            "  broker: {} -> {endpoint} (host {}, header {})",
            b.env, b.host, b.header
        );
    }
    for name in direct_credentials {
        let _ = writeln!(out, "  credential-clear-env: {name}");
    }
    if let Some(inst) = existing.as_ref().filter(|i| !i.meta.provenance.is_empty()) {
        render_guest_base_runtime(&mut out, &inst.meta.provenance, inst.meta.shell.as_deref());
    }
    Ok(out)
}

/// The guest's base-runtime record, in the lines native `policy --render`
/// prints for a native sandbox (`policy::render`), so the two can be read,
/// and compared, side by side.
fn render_guest_base_runtime(out: &mut String, records: &[GuestProvenance], shell: Option<&str>) {
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "base.runtime (revision {}; where shell and userland resolve in the guest):",
        crate::runtime::BASE_NAMES_REVISION
    );
    if let Some(shell) = shell {
        let _ = writeln!(out, "  shell: {shell}");
    }
    for r in records {
        let lookup = if r.form == "by-name" {
            format!("{} (by name)", r.name)
        } else {
            r.form.clone()
        };
        let _ = writeln!(out, "  {lookup:<24} {}", r.kind);
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for r in records {
        let kind = r.kind.split([':', ' ']).next().unwrap_or("");
        *counts.entry(kind).or_default() += 1;
    }
    let totals = counts
        .iter()
        .map(|(k, n)| format!("{k} {n}"))
        .collect::<Vec<_>>()
        .join(", ");
    let _ = writeln!(out, "  totals: {totals}");
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmWhyVerdict {
    pub allowed: bool,
    pub detail: String,
}

pub fn explain_vm_why_host(
    network_default_allow: bool,
    plan: &VmAuthorityPlan,
    requested_egress: &[String],
    brokers: &[BrokerDecl],
    host: &str,
    provisioning: bool,
) -> VmWhyVerdict {
    let egress_allow = &plan.granted_egress[..];
    if network_default_allow {
        return VmWhyVerdict {
            allowed: false,
            detail: "VM mode refuses `network.default = \"allow\"`; declare explicit hosts under `network.allow`".to_owned(),
        };
    }
    let normalized = host.trim().trim_end_matches('.');
    if normalized.eq_ignore_ascii_case("localhost")
        || normalized.to_ascii_lowercase().ends_with(".localhost")
    {
        return VmWhyVerdict {
            allowed: false,
            detail: "denied: localhost destinations are refused by VM egress policy".to_owned(),
        };
    }
    if let Ok(ip) = normalized.parse::<IpAddr>()
        && is_forbidden_private_or_local_ip(ip)
    {
        return VmWhyVerdict {
            allowed: false,
            detail: format!("denied: private or local IP `{ip}` is refused by VM egress policy"),
        };
    }
    if provisioning {
        return VmWhyVerdict {
            allowed: false,
            detail: "denied: VM mode runs no provisioning phase yet, so [provisioning.network].allow grants nothing".to_owned(),
        };
    }
    let filter = nono::HostFilter::new_strict(egress_allow);
    if !filter.check_host(host, &[]).is_allowed() {
        let requested = nono::HostFilter::new_strict(requested_egress)
            .check_host(host, &[])
            .is_allowed();
        return VmWhyVerdict {
            allowed: false,
            detail: if requested {
                "denied: requested by this project's [network].allow but not granted for VM mode; accept it with `devcroft runtime grant`".to_owned()
            } else {
                "denied: not in VM [network].allow".to_owned()
            },
        };
    }
    if !provisioning
        && let Some((idx, _)) = brokers
            .iter()
            .enumerate()
            .find(|(_, b)| b.host.eq_ignore_ascii_case(normalized))
    {
        let prefix = crate::proxy::broker_prefix(idx);
        let endpoint = crate::proxy::broker_endpoint(VM_GUEST_EGRESS_PROXY_PORT, &prefix);
        return VmWhyVerdict {
            allowed: true,
            detail: format!(
                "allowed via host egress proxy broker route {endpoint} (raw CONNECT refused; credential injected by host proxy)"
            ),
        };
    }
    VmWhyVerdict {
        allowed: true,
        detail: format!(
            "allowed via host egress proxy (guest 127.0.0.1:{VM_GUEST_EGRESS_PROXY_PORT} -> vsock:1027 -> nono-proxy)"
        ),
    }
}

pub fn explain_vm_why_env(
    plan: &VmAuthorityPlan,
    env_vars: &BTreeMap<String, String>,
    brokers: &[BrokerDecl],
    direct_credentials: &[String],
    name: &str,
) -> VmWhyVerdict {
    let egress_allow = &plan.granted_egress[..];
    for (idx, b) in brokers.iter().enumerate() {
        if b.env == name {
            return VmWhyVerdict {
                allowed: true,
                detail: format!(
                    "injected per session as a placeholder by [[credentials.broker]] for {} (real secret stays on host proxy)",
                    b.host
                ),
            };
        }
        if b.endpoint_env == name {
            let prefix = crate::proxy::broker_prefix(idx);
            let endpoint = crate::proxy::broker_endpoint(VM_GUEST_EGRESS_PROXY_PORT, &prefix);
            return VmWhyVerdict {
                allowed: true,
                detail: format!("set per session to {endpoint} by [[credentials.broker]]"),
            };
        }
    }
    if !egress_allow.is_empty()
        && matches!(
            name,
            "HTTP_PROXY" | "http_proxy" | "HTTPS_PROXY" | "https_proxy" | "NO_PROXY" | "no_proxy"
        )
    {
        return VmWhyVerdict {
            allowed: true,
            detail: format!(
                "set per session for guest loopback egress proxy relay (127.0.0.1:{VM_GUEST_EGRESS_PROXY_PORT})"
            ),
        };
    }
    if direct_credentials.iter().any(|c| c == name) {
        return VmWhyVerdict {
            allowed: true,
            detail: "delivered in clear per session from user `[credentials] env`".to_owned(),
        };
    }
    if plan.granted_forward.iter().any(|f| f == name) {
        return VmWhyVerdict {
            allowed: true,
            detail: "forwarded per session from the host shell: requested by `[env] forward`, granted by you for VM mode".to_owned(),
        };
    }
    if plan.refused_forward.iter().any(|f| f == name) {
        return VmWhyVerdict {
            allowed: false,
            detail: "denied: requested by this project's `[env] forward` but not granted for VM mode; accept it with `devcroft runtime grant`".to_owned(),
        };
    }
    if env_vars.contains_key(name) {
        return VmWhyVerdict {
            allowed: true,
            detail: "set per session from manifest `[env.vars]` literal".to_owned(),
        };
    }
    VmWhyVerdict {
        allowed: false,
        detail: "absent: VM sessions do not inherit ambient host environment variables".to_owned(),
    }
}

/// The host directories a VM instance of this project shares, without
/// creating anything: the recorded set for an existing instance, else the
/// paths `up --vm` would share.
pub fn expected_share_paths(sandbox_name: &str, project_root: &Path) -> Vec<HelperShare> {
    if let Ok(Some(inst)) = load_vm_instance(sandbox_name)
        && !inst.meta.shares.is_empty()
    {
        return inst.meta.shares;
    }
    let workspace = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let home = crate::services::artifact_dir(&workspace, sandbox_name).join("home");
    let mut shares = vec![
        HelperShare {
            role: ShareRole::Workspace,
            host_path: workspace,
        },
        HelperShare {
            role: ShareRole::Home,
            host_path: home,
        },
    ];
    if let Ok(paths) = StatePaths::new(sandbox_name) {
        shares.push(HelperShare {
            role: ShareRole::Temp,
            host_path: crate::runtime::local_temp::path(&paths.root),
        });
    }
    shares
}

/// What the guest keeper writes to name the sandbox's user: guest files, which
/// say nothing of the host's files at the same paths.
const GUEST_IDENTITY_FILES: [&str; 3] = ["/etc/passwd", "/etc/group", "/etc/hosts"];

pub fn explain_vm_why_path(
    shares: &[HelperShare],
    protect: &[HelperProtection],
    path: &str,
    op: &str,
) -> VmWhyVerdict {
    let asked = Path::new(path);
    if GUEST_IDENTITY_FILES.iter().any(|f| Path::new(f) == asked) {
        let allowed = op == "read";
        return VmWhyVerdict {
            allowed,
            detail: format!(
                "{} ({op}): {path} is the guest's own read-only file, naming only the sandbox's user and loopback (origin: identity); the host's {path} is unreachable",
                if allowed { "allowed" } else { "denied" }
            ),
        };
    }
    // A path that doesn't exist yet still has a real parent.
    let resolved = fs::canonicalize(asked).unwrap_or_else(|_| {
        match (
            asked.parent().and_then(|p| fs::canonicalize(p).ok()),
            asked.file_name(),
        ) {
            (Some(parent), Some(name)) => parent.join(name),
            _ => asked.to_path_buf(),
        }
    });
    if let Some(p) = protect.iter().find(|p| {
        resolved.starts_with(&p.path) && (p.access == ProtectedAccess::None || op != "read")
    }) {
        return VmWhyVerdict {
            allowed: false,
            detail: match p.access {
                ProtectedAccess::None => format!(
                    "denied ({op}): {} is hidden from the sandbox, as a native sandbox hides it",
                    p.path.display()
                ),
                ProtectedAccess::ReadOnly => format!(
                    "denied ({op}): {} is read-only in an untrusted checkout, because Git on the host executes what it names; run `devcroft trust` to approve",
                    p.path.display()
                ),
            },
        };
    }
    let listed = shares
        .iter()
        .map(|s| s.host_path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(share) = shares.iter().find(|s| resolved.starts_with(&s.host_path)) {
        let role = match share.role {
            ShareRole::Workspace => "the project",
            ShareRole::Home => "the sandbox's HOME",
            ShareRole::Temp => "the sandbox's scratch directory",
        };
        return VmWhyVerdict {
            allowed: true,
            detail: format!(
                "allowed ({op}): inside {role}, shared into the guest through virtio-fs at {}, as a native sandbox can {op} it",
                share.host_path.display()
            ),
        };
    }
    VmWhyVerdict {
        allowed: false,
        detail: format!(
            "denied ({op}): VM mode shares only {listed} through virtio-fs; `{path}` is outside them and unreachable from the guest"
        ),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_boot_limit_starts_when_the_helper_has_verified_its_inputs() {
        let log = std::env::temp_dir().join(format!("dc-vm-ready-{}", std::process::id()));
        let event = format!("{{{HELPER_BOOT_EVENT}}}\n");
        // An earlier boot's event is not this one's.
        fs::write(&log, &event).unwrap();
        let mut limit = ReadyLimit::before_spawn(&log);
        assert_eq!(limit.exceeded(), None);
        assert!(!limit.booting);
        limit.deadline = Instant::now();
        assert_eq!(limit.exceeded(), Some("verifying the boot artifacts"));

        // Slow verification takes nothing from the boot.
        fs::write(&log, format!("{event}{event}")).unwrap();
        assert_eq!(limit.exceeded(), None);
        assert!(limit.booting && limit.deadline > Instant::now() + BOOT_TIMEOUT / 2);
        limit.deadline = Instant::now();
        assert_eq!(limit.exceeded(), Some("booting"));
        fs::remove_file(log).unwrap();
    }

    #[test]
    fn an_up_that_fails_stops_what_it_started_and_a_recorded_one_does_not() {
        let dir = std::env::temp_dir().join(format!("dc-vm-started-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let sleeper = || {
            spawn_detached_helper(
                Path::new("/bin/sleep"),
                &[OsStr::new("30")],
                &dir.join("log"),
            )
            .unwrap()
        };
        let (failed, recorded) = (sleeper(), sleeper());
        assert!(is_owned_helper_alive(&failed));
        drop(StartedProcesses(vec![failed.clone()]));
        assert!(!is_owned_helper_alive(&failed));

        let mut started = StartedProcesses(vec![recorded.clone()]);
        started.recorded();
        drop(started);
        assert!(is_owned_helper_alive(&recorded));
        terminate_owned_helper_group(&recorded, Duration::from_secs(1));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn guest_resolutions_are_classified_as_native_classifies_them() {
        let raw = "sh\tby-name\t/nix/store/abc-bash/bin/sh\t/nix/store/abc-bash/bin/bash\n\
                   ls\tby-name\t/runtime/ls\t/guest-runtime\n\
                   grep\tby-name\t\t\n\
                   nc\t/bin/nc\t/bin/nc\t/bin/busybox";
        let records = parse_provenance(raw);
        assert_eq!(records[0].kind, "closure:/nix/store/abc-bash/bin/bash");
        assert_eq!(
            records[1].kind,
            format!("runtime:gen-{}:/runtime/ls", crate::runtime::GENERATION)
        );
        assert_eq!(records[2].kind, "absent (not present)");
        assert_eq!(records[3].kind, "image:/bin/busybox");
        assert_eq!(
            provenance_summary(&records),
            "1 absent, 1 closure, 1 runtime"
        );
        // Every base name is probed by name and at each absolute path.
        let script = provenance_probe_script();
        for name in crate::runtime::BASE_NAMES {
            assert!(script.contains(&format!(" {name} by-name ")), "{name}");
        }
        assert!(script.contains("/usr/bin/env"));
    }

    #[test]
    fn sessions_start_in_the_host_directory_when_the_project_is_shared() {
        let root = manifest_project("cwd", "[sandbox]\nname = \"t\"\n");
        fs::create_dir_all(root.join("crates/core")).unwrap();
        let outside = std::env::temp_dir().join(format!("dvc-cwd-out-{}", std::process::id()));
        fs::create_dir_all(&outside).unwrap();
        let outside = fs::canonicalize(&outside).unwrap();
        let mut meta: VmCliMetadata = serde_json::from_value(serde_json::json!({
            "schema": 1, "sandbox_name": "t", "project_root": root,
            "controller_dir": "/c", "instance_dir": "/i", "private_disk": "/i/state.img",
            "helper_log": "/c/helper.log", "ssh_identity_file": "/c/id",
            "ssh_known_hosts": "/c/known_hosts", "guest_boot_state": 0,
            "manifest_path": "/m", "vcpus": 2, "memory_mib": 512
        }))
        .unwrap();
        // An instance without shares keeps the copied workspace.
        assert_eq!(
            map_guest_cwd(&meta, &root.join("crates/core")),
            "/workspace"
        );
        meta.shares = vec![HelperShare {
            role: ShareRole::Workspace,
            host_path: root.clone(),
        }];
        let sub = root.join("crates/core");
        assert_eq!(map_guest_cwd(&meta, &sub), sub.to_string_lossy());
        assert_eq!(map_guest_cwd(&meta, &outside), root.to_string_lossy());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    fn manifest_project(tag: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dvc-plan-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("devcroft.toml"), body).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn vm_authority_refuses_what_the_user_has_not_granted() {
        let root = manifest_project("refuse", "[sandbox]\nname = \"t\"\n");
        let egress = vec!["api.example.com".to_owned(), "cdn.example.com".to_owned()];
        let forward = vec!["AWS_SECRET_ACCESS_KEY".to_owned()];
        let store = RuntimeGrantStore::default();
        let plan = plan_vm_authority_with(&store, &root, &egress, &forward, &[], 2, 512).unwrap();
        assert!(plan.granted_egress.is_empty());
        assert_eq!(plan.refused_egress(), egress.as_slice());
        assert!(plan.granted_forward.is_empty());
        assert_eq!(plan.refused_forward, forward);
        let refusal = plan.refusal().unwrap();
        assert!(refusal.contains("AWS_SECRET_ACCESS_KEY"), "{refusal}");
        assert!(refusal.contains("devcroft runtime grant"), "{refusal}");
        // Nothing that was refused renders as granted.
        assert!(plan.compiled.runtime_egress.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn granted_vm_authority_is_what_the_proxy_gets_until_the_manifest_changes() {
        let root = manifest_project("grant", "[sandbox]\nname = \"t\"\n");
        let egress = vec!["API.example.com".to_owned()];
        let forward = vec!["GITHUB_TOKEN".to_owned()];
        let project = ProjectIdentity::from_root(&root).unwrap();
        let definition = project_definition_sha256(&root).unwrap();
        let mut store = RuntimeGrantStore::default();
        store.grant_vm_access(
            &project,
            &definition,
            egress.clone(),
            forward.clone(),
            "unix:1",
        );
        let plan = plan_vm_authority_with(&store, &root, &egress, &forward, &[], 2, 512).unwrap();
        assert!(plan.refusal().is_none());
        // The proxy allowlist is derived from the same compiled value render shows.
        assert_eq!(plan.granted_egress, egress);
        assert_eq!(
            plan.compiled
                .runtime_egress
                .iter()
                .map(|g| g.host.as_str())
                .collect::<Vec<_>>(),
            ["api.example.com"]
        );
        assert_eq!(plan.granted_forward, forward);
        // Preparation reaches the exploration profile, the same list the
        // preparation VM's proxy is started with; no setup phase runs.
        let prep: Vec<&str> = plan
            .compiled
            .preparation_egress
            .iter()
            .map(|g| g.host.as_str())
            .collect();
        assert_eq!(
            prep,
            ExplorationProfileV1::default_profile()
                .allowed_registries
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
        assert!(
            plan.compiled
                .preparation_egress
                .iter()
                .all(|g| g.origin == crate::vm::authority::AuthorityOrigin::ProfileExploration)
        );
        assert!(plan.compiled.setup_egress.is_empty());
        // A changed manifest is asked again.
        fs::write(root.join("devcroft.toml"), "[sandbox]\nname = \"t2\"\n").unwrap();
        let plan = plan_vm_authority_with(&store, &root, &egress, &forward, &[], 2, 512).unwrap();
        assert!(plan.refusal().is_some());
        let _ = fs::remove_dir_all(&root);
    }

    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn parse_and_probe_live_control_roundtrips_ping_and_shutdown() {
        let base = std::env::temp_dir().join(format!("dc-vm-clictl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let sock = base.join("control.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            for stream in listener.incoming().take(2).flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut w = stream;
                w.write_all(b"READY 1 state=7 ro=1 landlock=5 policy=1\n")
                    .unwrap();
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() {
                    if let Some(tok) = line.trim_end().strip_prefix("PING ") {
                        writeln!(w, "PONG {tok}").unwrap();
                    } else if let Some(rest) = line.trim_end().strip_prefix("SHUTDOWN 7 ") {
                        writeln!(w, "SYNCED 7 {rest}").unwrap();
                    }
                }
            }
        });

        let ping = probe_live_control(&sock, Duration::from_secs(2)).unwrap();
        assert_eq!(ping.guest_state, 7);

        let nonce = "a".repeat(64);
        let (st, reply) = send_live_shutdown(&sock, &nonce, Duration::from_secs(2)).unwrap();
        assert_eq!(st, 7);
        assert_eq!(reply, format!("SYNCED 7 {nonce}"));

        server.join().unwrap();
        let _ = fs::remove_dir_all(&base);
    }
}
