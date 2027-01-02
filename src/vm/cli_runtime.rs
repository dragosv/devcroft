//! Host-side opt-in VM CLI orchestration (`up --runtime vm`, `down`, `rm`, `status`,
//! `logs`, `ps`, `exec`, `shell`, `proxy`, `ssh-config`, and `runtime` grants).
//!
//! Coordinates the Phase 1–4 `crate::vm` primitives against the real `devcroft`
//! CLI without altering native `process`-tier defaults (`meta.json` stays untouched).

use crate::runtime::provenance::{Absence, BY_NAME, Entry, Provenance, Record, in_store};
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

mod authority;
mod bundle;
mod lifecycle;
mod render;
mod workspace;

pub use authority::*;
pub use bundle::*;
pub use lifecycle::*;
pub use render::*;
pub use workspace::*;

pub const VM_CLI_META_SCHEMA_V1: u32 = 1;

pub const DEFAULT_VM_VCPUS: u8 = 2;

pub const DEFAULT_VM_MEMORY_MIB: u32 = 1024;

pub const PRIVATE_STATE_DISK_BYTES: u64 = 1024 * 1024;

pub const VM_GUEST_EGRESS_PROXY_PORT: u16 = 18080;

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
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "readable_record"
    )]
    pub provenance: Option<Record>,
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

/// A record in this version's form, or none: an instance that an older
/// devcroft recorded differently must still load, to be stopped or restarted.
fn readable_record<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Record>, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).ok())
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

/// What a sandbox name stands for
/// (`align-vm-runtime-with-native` D7).
pub enum Instance {
    /// A native sandbox, or none yet.
    Native,
    Vm(Box<VmCliInstance>),
}

impl Instance {
    pub fn find(sandbox_name: &str) -> Result<Self, VmCliError> {
        Ok(load_vm_instance(sandbox_name)?.map_or(Self::Native, |vm| Self::Vm(Box::new(vm))))
    }

    pub fn is_vm(&self) -> bool {
        matches!(self, Self::Vm(_))
    }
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

pub(crate) fn random_hex(bytes: usize) -> String {
    let mut raw = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut raw);
    let mut out = String::with_capacity(bytes * 2);
    for b in raw {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub(crate) fn log_tail(path: &Path, max_lines: usize) -> String {
    let Ok(text) = fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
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

#[cfg(test)]
mod tests {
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
