//! `status`, `logs`, `ps` (task 4.3): read-only views over a sandbox's
//! state. `status`/`ps` need the keeper's live session count, which lives
//! only in its in-memory registry — reachable solely via a `Query` frame
//! over the control socket (keeper/protocol.rs), not from state-dir files.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use crate::config::Manifest;
use crate::keeper::protocol::{self, Frame, QueryResult};
use crate::policy::{self, DegradedCapability};
use crate::provider::{self, ProviderEntry};

use super::state::{self, AgentMetaState, Health, Meta, StatePaths};

/// Schema version for `devcroft status --json` (`add-ux-diagnostics` D5).
pub const STATUS_SCHEMA_VERSION: u32 = 1;

/// Bounded read/write timeout for live keeper `Query` probes so a wedged
/// keeper reports `unknown` instead of hanging `status`.
pub const KEEPER_QUERY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeeperStatus {
    /// No pidfile: never started, or cleanly torn down (`rm`, or `down`
    /// followed by nothing since).
    None,
    /// pidfile present but dead or unresponsive — needs `up` to recover.
    Stale,
    Healthy {
        uptime_secs: u64,
        session_count: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxStatus {
    pub name: String,
    pub keeper: KeeperStatus,
    /// `None` when staleness can't be determined (no successful `up` yet
    /// recorded meta, or the environment can no longer be inspected —
    /// e.g. `.flox/` was removed). Distinct from `Some(false)` (checked,
    /// fresh).
    pub env_stale: Option<bool>,
    pub degraded: Vec<DegradedCapability>,
    /// The concrete backend the isolation tier resolved to at the last
    /// `up` (`"process"`, `"gvisor/systrap"`, ...) — add-hardened-tier's
    /// "status shows isolation: hardened (gvisor/systrap)" requirement.
    /// `None` when no `up` has ever recorded meta for this sandbox yet;
    /// distinct from an empty string, which never occurs.
    pub isolation: Option<String>,
    /// Live per-service state, queried from process-compose at call time
    /// rather than recorded at `up` — unlike `isolation`, this changes
    /// after `up` returns, so `meta.json` would only ever hold a stale
    /// snapshot — then reconciled against the service names `up`
    /// recorded, which is what lets a declared-but-absent service or an
    /// unreachable supervisor be reported rather than vanish.
    /// `None` only when the sandbox declares no services and none are
    /// running; an empty report never occurs.
    pub services: Option<crate::services::ServicesReport>,
    /// The ports `up` allocated (`add-port-allocation`), as recorded: still
    /// the sandbox's while it is down, which is why the caller says whether
    /// anything is listening rather than printing them bare.
    pub allocations: Vec<super::state::Allocation>,
    /// Whether the sandbox needs a human (`agent-attention`), as its agent
    /// last said — `Err` with why when there is a report devcroft will not
    /// show. Reported beside the keeper's health, never folded into it.
    pub attention: Attention,
    /// Where shell and userland resolve, as the last `up` recorded it
    /// (`add-runtime-provenance`). `None` when no `up` recorded one.
    pub base_runtime: Option<crate::runtime::provenance::Record>,
    /// The runtime generation the sandbox's keeper started with
    /// (`add-own-userland`); `None` before the runtime existed.
    pub runtime_generation: Option<u32>,
    /// Whether its `sh` is the runtime's shell, the environment having none.
    pub runtime_shell: bool,
    /// Who the sandbox runs as; `None` before it had an identity of its own.
    pub sandbox_identity: Option<crate::identity::SandboxIdentity>,
    /// The session locale `up` resolved (`add-session-locale` D7); `None`
    /// when it wasn't recorded.
    pub session_locale: Option<crate::locale::SessionLocale>,
    /// Trust state recorded when the generation started (`add-manifest-approval`).
    pub trust_state: Option<crate::trust::TrustState>,
    /// SHA-256 of the manifest bytes recorded for this generation.
    pub manifest_sha256: Option<String>,
    /// Current SHA-256 of `devcroft.toml` on disk, if readable.
    pub current_manifest_sha256: Option<String>,
    /// Whether the file on disk still matches `manifest_sha256`.
    pub manifest_matches_disk: Option<bool>,
    /// Manifest keys not applied because the generation started untrusted.
    pub not_applied: Vec<crate::trust::NotApplied>,
    /// Whether `devcroft.toml` is masked or denied inside the sandbox.
    pub manifest_visibility: Option<String>,
}

/// What a sandbox's agent said needs a human, from `devcroft agent
/// attention` (`fleet::report`): `Ok(None)` when nothing does.
pub type Attention = Result<Option<crate::fleet::report::Note>, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxSummary {
    pub name: String,
    pub keeper: KeeperStatus,
    pub project_root: Option<String>,
    /// The service names the last `up` recorded, so `ps` can reconcile
    /// the supervisor's live answer against them exactly as `status`
    /// does — without it, `ps` reports a dead supervisor as no services.
    pub declared_services: Vec<String>,
    /// As [`SandboxStatus::attention`], so that one `ps` answers which
    /// sandbox is waiting, rather than a `status` per sandbox.
    pub attention: Attention,
}

#[derive(Debug)]
pub enum StatusError {
    State(io::Error),
    Keeper(String),
}

impl From<io::Error> for StatusError {
    fn from(e: io::Error) -> Self {
        StatusError::State(e)
    }
}

impl fmt::Display for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StatusError::State(e) => write!(f, "state: {e}"),
            StatusError::Keeper(msg) => write!(f, "keeper: {msg}"),
        }
    }
}

impl std::error::Error for StatusError {}

/// One endpoint derived from persisted topology and port grants
/// (`add-ux-diagnostics-phase3` D1).
///
/// Explicitly separates four distinct facts: grant/port mapping, reachability
/// topology, listener observation (`"not_probed"`), and live service
/// readiness. Never deduces a URL scheme from a port number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EndpointDto {
    pub port: u16,
    /// `"allocated"`, `"service_port"`, or `"declared_port"`.
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub var: Option<String>,
    /// `"namespace_local_via_ssh_tunnel"`, `"host_loopback"`, `"not_running"`,
    /// or `"unknown"`.
    pub reachability: &'static str,
    /// Always `"not_probed"` unless a live port probe exists; a grant alone
    /// never proves a listener is currently bound.
    pub listener: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_health: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_readiness: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tunnel_hint: Option<String>,
}

/// Terminal outcome of `devcroft status --wait` (`add-ux-diagnostics-phase3` D2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    Ready,
    StartedNoProbe,
    NoServices,
    Failed,
    SupervisorUnreachable,
    Timeout,
}

impl WaitOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            WaitOutcome::Ready => "ready",
            WaitOutcome::StartedNoProbe => "started_no_probe",
            WaitOutcome::NoServices => "no_services",
            WaitOutcome::Failed => "failed",
            WaitOutcome::SupervisorUnreachable => "supervisor_unreachable",
            WaitOutcome::Timeout => "timeout",
        }
    }

    pub fn exit_code(self) -> i32 {
        match self {
            WaitOutcome::Ready | WaitOutcome::StartedNoProbe | WaitOutcome::NoServices => 0,
            WaitOutcome::Failed | WaitOutcome::Timeout => 1,
            WaitOutcome::SupervisorUnreachable => 5,
        }
    }
}

/// Summary attached to [`StatusView`] when `devcroft status --wait` completes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WaitSummary {
    pub outcome: &'static str,
    pub elapsed_ms: u64,
    pub timeout_secs: u64,
    pub detail: String,
}

/// One actionable next-step recommendation derived solely from [`StatusView`]
/// (`add-ux-diagnostics-phase2` D2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NextStep {
    /// An existing `devcroft` command valid for the selected sandbox/generation.
    pub command: String,
    /// Why this step applies to the current view.
    pub reason: String,
    /// `"read_only"`, `"non_destructive"`, or `"destructive_validate_first"`.
    pub safety: &'static str,
}

/// Versioned public status view shared by `devcroft status` (text) and
/// `devcroft status --json` (`add-ux-diagnostics` D5).
///
/// Deliberately separate from internal [`Meta`]: never includes `proxy_token`
/// or secret values, keeps `desired`, `recorded`, and `observed` distinct,
/// and never backfills unobserved or legacy fields from the current manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusView {
    pub schema_version: u32,
    pub sandbox: String,
    pub desired: DesiredStatus,
    pub recorded: RecordedStatus,
    pub observed: ObservedStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_steps: Option<Vec<NextStep>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait: Option<WaitSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DegradedCapabilityDto {
    pub aspect: String,
    pub reason: String,
    pub fallback: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DesiredStatus {
    /// `"present"`, `"missing"`, or `"invalid"`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub project_root: Option<String>,
    pub manifest_path: Option<String>,
    pub manifest_sha256: Option<String>,
    pub provider: Option<String>,
    pub guarantee_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_mode: Option<String>,
    pub degraded_capabilities: Option<Vec<DegradedCapabilityDto>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotAppliedDto {
    pub key: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AllocationDto {
    pub service: String,
    pub var: String,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrokerRefDto {
    pub env: String,
    pub host: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostRuntimeEntryDto {
    pub name: String,
    pub lookup: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BaseRuntimeDto {
    pub counts: BTreeMap<String, usize>,
    pub host_entries: Vec<HostRuntimeEntryDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecordedAgentDto {
    /// `"unset"`, `"disabled"`, or `"selected"`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection_provenance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecordedToolsDto {
    pub path: String,
    pub provider: String,
    pub source: String,
    pub shadowed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrewKegDto {
    pub name: String,
    pub version: String,
    pub installed_by: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecordedBrewDto {
    pub prefix: String,
    pub kegs: Vec<BrewKegDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecordedStatus {
    /// `"present"`, `"absent"`, or `"unreadable"`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub project_root: Option<String>,
    /// Active provider recorded at `up`; `None` for legacy records (never
    /// backfilled from `desired.provider`).
    pub provider: Option<String>,
    pub isolation: Option<String>,
    pub resolved_backend: Option<String>,
    pub trust_state: Option<&'static str>,
    pub manifest_sha256: Option<String>,
    pub not_applied: Vec<NotAppliedDto>,
    pub manifest_visibility: Option<String>,
    pub declared_services: Vec<String>,
    pub allocations: Vec<AllocationDto>,
    /// Persisted network topology: `"private_namespace"`, `"shared_loopback"`,
    /// or `"unknown"` (legacy `Meta` without `network_isolated`).
    pub topology: &'static str,
    /// Structured endpoints separating port grants, reachability topology,
    /// listener observation (`"not_probed"`), and service readiness.
    pub endpoints: Vec<EndpointDto>,
    pub runtime_generation: Option<u32>,
    pub runtime_shell: bool,
    pub base_runtime: Option<BaseRuntimeDto>,
    pub sandbox_identity: Option<String>,
    pub session_locale: Option<String>,
    pub credentials: Vec<String>,
    pub brokers: Vec<BrokerRefDto>,
    pub agent: Option<RecordedAgentDto>,
    pub tools: Option<RecordedToolsDto>,
    pub brew: Option<RecordedBrewDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservedKeeper {
    /// `"not_running"`, `"stale"`, `"healthy"`, or `"unknown"`.
    pub state: &'static str,
    pub uptime_secs: Option<u64>,
    pub session_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservedDrift {
    /// `"fresh"`, `"stale"`, or `"unknown"`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservedManifestDrift {
    /// `"matches"`, `"changed"`, or `"unknown"`.
    pub state: &'static str,
    pub current_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservedServiceDto {
    pub name: String,
    /// `"running"`, `"exited"`, `"failed"`, `"pending"`, `"skipped"`, or `"not_started"`.
    pub health: &'static str,
    pub health_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    pub pid: Option<i64>,
    /// `"ready"`, `"not_ready"`, or `"no_probe"`.
    pub readiness: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservedServices {
    /// `"none"`, `"ok"`, `"degraded"`, `"unreachable"`, or `"unknown"`.
    pub state: &'static str,
    pub entries: Vec<ObservedServiceDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supervisor_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservedAttention {
    /// `"none"`, `"raised"`, or `"unknown"`.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_at_unix: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservedAgentDrift {
    pub stale: bool,
    pub recipe_removed: bool,
    pub default_differs: bool,
    pub upgrade_command: String,
    pub adopt_default_command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PinEntryDto {
    pub name: String,
    pub pin: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservedPins {
    pub provider: String,
    /// `"ok"` or `"unknown"`.
    pub state: &'static str,
    pub entries: Vec<PinEntryDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_pinned_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservedStatus {
    pub keeper: ObservedKeeper,
    pub env_drift: ObservedDrift,
    pub manifest_drift: ObservedManifestDrift,
    pub services: ObservedServices,
    pub attention: ObservedAttention,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools_drift: Option<ObservedDrift>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_drift: Option<ObservedAgentDrift>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pins: Option<ObservedPins>,
}

/// Desired-side input for [`status_view`].
pub enum DesiredManifestInput<'a> {
    Present {
        manifest: &'a Manifest,
        project_root: &'a Path,
        manifest_path: &'a Path,
        manifest_sandbox_name: &'a str,
    },
    Missing {
        reason: String,
    },
    Invalid {
        project_root: Option<&'a Path>,
        reason: String,
    },
}

/// Builds the complete versioned [`StatusView`] for `sandbox_name` using a
/// single pass over desired manifest, recorded `Meta`, and bounded live
/// probes. Both `devcroft status` and `devcroft status --json` render from
/// this view.
pub fn status_view(
    sandbox_name: &str,
    desired_input: DesiredManifestInput<'_>,
    cwd: &Path,
) -> Result<StatusView, StatusError> {
    let paths = StatePaths::new(sandbox_name)?;
    status_view_in(sandbox_name, &paths, desired_input, cwd)
}

/// [`status_view`] against an explicit [`StatePaths`] directory (used by
/// [`status_view`] and unit tests).
pub(crate) fn status_view_in(
    sandbox_name: &str,
    paths: &StatePaths,
    desired_input: DesiredManifestInput<'_>,
    cwd: &Path,
) -> Result<StatusView, StatusError> {
    let (desired, desired_manifest, desired_project_root, manifest_sandbox_name) =
        match desired_input {
            DesiredManifestInput::Present {
                manifest,
                project_root,
                manifest_path,
                manifest_sandbox_name,
            } => {
                let kind = provider::ProviderKind::from_name(&manifest.env.provider).ok();
                let sha = crate::config::load_verified_at(project_root)
                    .ok()
                    .map(|l| l.sha256);
                let degraded = policy::detect_degraded(&policy::compile(manifest))
                    .into_iter()
                    .map(|d| DegradedCapabilityDto {
                        summary: d.to_string(),
                        aspect: d.aspect.to_string(),
                        reason: d.reason.to_string(),
                        fallback: d.fallback.to_string(),
                    })
                    .collect();
                (
                    DesiredStatus {
                        state: "present",
                        error: None,
                        project_root: Some(project_root.display().to_string()),
                        manifest_path: Some(manifest_path.display().to_string()),
                        manifest_sha256: sha,
                        provider: Some(manifest.env.provider.clone()),
                        guarantee_tier: kind.as_ref().map(|k| k.tier().describe().to_string()),
                        native_mode: kind.as_ref().and_then(|k| k.native().map(str::to_string)),
                        degraded_capabilities: Some(degraded),
                    },
                    Some(manifest),
                    Some(project_root.to_path_buf()),
                    Some(manifest_sandbox_name),
                )
            }
            DesiredManifestInput::Missing { reason } => (
                DesiredStatus {
                    state: "missing",
                    error: Some(reason),
                    project_root: None,
                    manifest_path: None,
                    manifest_sha256: None,
                    provider: None,
                    guarantee_tier: None,
                    native_mode: None,
                    degraded_capabilities: None,
                },
                None,
                None,
                None,
            ),
            DesiredManifestInput::Invalid {
                project_root,
                reason,
            } => (
                DesiredStatus {
                    state: "invalid",
                    error: Some(reason),
                    project_root: project_root.map(|p| p.display().to_string()),
                    manifest_path: project_root.map(|p| {
                        p.join(crate::config::MANIFEST_FILE_NAME)
                            .display()
                            .to_string()
                    }),
                    manifest_sha256: None,
                    provider: None,
                    guarantee_tier: None,
                    native_mode: None,
                    degraded_capabilities: None,
                },
                None,
                project_root.map(Path::to_path_buf),
                None,
            ),
        };

    let observed_keeper = match keeper_status(paths) {
        Ok(KeeperStatus::None) => ObservedKeeper {
            state: "not_running",
            uptime_secs: None,
            session_count: None,
            error: None,
        },
        Ok(KeeperStatus::Stale) => ObservedKeeper {
            state: "stale",
            uptime_secs: None,
            session_count: None,
            error: None,
        },
        Ok(KeeperStatus::Healthy {
            uptime_secs,
            session_count,
        }) => ObservedKeeper {
            state: "healthy",
            uptime_secs: Some(uptime_secs),
            session_count: Some(session_count),
            error: None,
        },
        Err(e) => ObservedKeeper {
            state: "unknown",
            uptime_secs: None,
            session_count: None,
            error: Some(e.to_string()),
        },
    };

    let meta_result = state::read_meta(&paths.meta);
    let (mut recorded, meta_opt): (RecordedStatus, Option<Meta>) = match meta_result {
        Ok(Some(meta)) => {
            let rec = recorded_status_from_meta(&meta, paths);
            (rec, Some(meta))
        }
        Ok(None) => (
            RecordedStatus {
                state: "absent",
                error: None,
                project_root: None,
                provider: None,
                isolation: None,
                resolved_backend: None,
                trust_state: None,
                manifest_sha256: None,
                not_applied: Vec::new(),
                manifest_visibility: None,
                declared_services: Vec::new(),
                allocations: Vec::new(),
                topology: "unknown",
                endpoints: Vec::new(),
                runtime_generation: None,
                runtime_shell: false,
                base_runtime: None,
                sandbox_identity: None,
                session_locale: None,
                credentials: Vec::new(),
                brokers: Vec::new(),
                agent: None,
                tools: None,
                brew: None,
            },
            None,
        ),
        Err(e) => (
            RecordedStatus {
                state: "unreadable",
                error: Some(e.to_string()),
                project_root: None,
                provider: None,
                isolation: None,
                resolved_backend: None,
                trust_state: None,
                manifest_sha256: None,
                not_applied: Vec::new(),
                manifest_visibility: None,
                declared_services: Vec::new(),
                allocations: Vec::new(),
                topology: "unknown",
                endpoints: Vec::new(),
                runtime_generation: None,
                runtime_shell: false,
                base_runtime: None,
                sandbox_identity: None,
                session_locale: None,
                credentials: Vec::new(),
                brokers: Vec::new(),
                agent: None,
                tools: None,
                brew: None,
            },
            None,
        ),
    };

    // Environment drift: prefer the recorded generation's provider when
    // present, falling back to the desired manifest's provider for legacy
    // Meta records that predate `Meta.provider`.
    let provider_for_fingerprint = meta_opt
        .as_ref()
        .and_then(|m| m.provider.as_deref())
        .or_else(|| desired_manifest.map(|m| m.env.provider.as_str()));
    let env_drift = match (meta_opt.as_ref(), provider_for_fingerprint) {
        (Some(meta), Some(prov_name)) => match provider::ProviderKind::from_name(prov_name) {
            Ok(kind) => match kind.fingerprint(Path::new(&meta.project_root)) {
                Ok(current) if current != meta.env_fingerprint => ObservedDrift {
                    state: "stale",
                    detail: Some(provider_stale_noun(prov_name).to_string()),
                },
                Ok(_) => ObservedDrift {
                    state: "fresh",
                    detail: None,
                },
                Err(e) => ObservedDrift {
                    state: "unknown",
                    detail: Some(e.to_string()),
                },
            },
            Err(e) => ObservedDrift {
                state: "unknown",
                detail: Some(e.to_string()),
            },
        },
        _ => ObservedDrift {
            state: "unknown",
            detail: None,
        },
    };

    // Manifest drift: compare recorded manifest SHA-256 against the current
    // bytes at the recorded project root.
    let manifest_drift = match meta_opt.as_ref() {
        Some(meta) => match &meta.manifest_sha256 {
            Some(rec_sha) => match crate::config::load_verified_at(Path::new(&meta.project_root)) {
                Ok(loaded) if &loaded.sha256 == rec_sha => ObservedManifestDrift {
                    state: "matches",
                    current_sha256: Some(loaded.sha256),
                    error: None,
                },
                Ok(loaded) => ObservedManifestDrift {
                    state: "changed",
                    current_sha256: Some(loaded.sha256),
                    error: None,
                },
                Err(e) => ObservedManifestDrift {
                    state: "unknown",
                    current_sha256: None,
                    error: Some(e.to_string()),
                },
            },
            None => ObservedManifestDrift {
                state: "unknown",
                current_sha256: desired.manifest_sha256.clone(),
                error: None,
            },
        },
        None => ObservedManifestDrift {
            state: "unknown",
            current_sha256: desired.manifest_sha256.clone(),
            error: None,
        },
    };

    // Services observation: live supervisor query reconciled against recorded
    // `declared_services`.
    let services = match meta_opt.as_ref() {
        Some(meta) => {
            let socket = crate::services::socket_path(Path::new(&meta.project_root), sandbox_name);
            let report = crate::services::reconcile(
                &meta.declared_services,
                crate::services::supervisor().query(&socket),
            );
            observed_services_from_report(&report)
        }
        None if recorded.state == "unreadable" => ObservedServices {
            state: "unknown",
            entries: Vec::new(),
            supervisor_error: Some("recorded meta unreadable".to_string()),
        },
        None => ObservedServices {
            state: "none",
            entries: Vec::new(),
            supervisor_error: None,
        },
    };

    // Attention observation
    let observed_attention = match attention(
        meta_opt.as_ref().map(|m| m.project_root.as_str()),
        sandbox_name,
    ) {
        Ok(Some(note)) => ObservedAttention {
            state: "raised",
            message: Some(note.message),
            reported_at_unix: Some(note.at_unix),
            error: None,
        },
        Ok(None) => ObservedAttention {
            state: "none",
            message: None,
            reported_at_unix: None,
            error: None,
        },
        Err(e) => ObservedAttention {
            state: "unknown",
            message: None,
            reported_at_unix: None,
            error: Some(e),
        },
    };

    // Tools drift
    let tools_drift = {
        let recorded_tools = meta_opt.as_ref().and_then(|m| m.tools.as_ref());
        let wanted = match recorded_tools {
            Some(r) if r.source == crate::tooling::Source::Flag.as_str() => {
                Ok(crate::tooling::recorded_layer(r))
            }
            _ => crate::config::load_user_config()
                .map_err(|e| e.to_string())
                .and_then(|config| {
                    crate::tooling::select(None, &config).map_err(|e| e.to_string())
                }),
        };
        match wanted {
            Ok(wanted) => {
                if let Some(reason) = crate::tooling::stale_reason(recorded_tools, wanted.as_ref())
                {
                    Some(ObservedDrift {
                        state: "stale",
                        detail: Some(reason),
                    })
                } else if recorded_tools.is_some() {
                    Some(ObservedDrift {
                        state: "fresh",
                        detail: None,
                    })
                } else {
                    None
                }
            }
            Err(e) => Some(ObservedDrift {
                state: "unknown",
                detail: Some(e),
            }),
        }
    };

    // Agent staleness observation
    let agent_drift = match (
        meta_opt.as_ref().map(|m| &m.agent_state),
        desired_project_root.as_deref().or_else(|| {
            meta_opt
                .as_ref()
                .map(|m| Path::new(m.project_root.as_str()))
        }),
    ) {
        (Some(AgentMetaState::Selected(rec)), Some(proj_root)) => {
            crate::agent_package::Catalog::load().ok().map(|catalog| {
                let user_agent = crate::config::load_user_config().ok().and_then(|u| u.agent);
                let target = crate::agent_package::RemedyTarget {
                    cwd,
                    project_root: proj_root,
                    sandbox_name,
                    manifest_sandbox_name: manifest_sandbox_name.unwrap_or(sandbox_name),
                };
                let st = crate::agent_package::check_agent_staleness(
                    rec,
                    &catalog,
                    user_agent.as_ref(),
                    &target,
                );
                ObservedAgentDrift {
                    stale: st.stale,
                    recipe_removed: st.recipe_removed,
                    default_differs: st.default_differs,
                    upgrade_command: st.upgrade_command,
                    adopt_default_command: st.adopt_default_command,
                }
            })
        }
        _ => None,
    };

    // Artifact provider lock pins (`mise` / `pixi`)
    let pins_provider = meta_opt
        .as_ref()
        .and_then(|m| m.provider.as_deref())
        .or_else(|| desired_manifest.map(|m| m.env.provider.as_str()));
    let pins = match pins_provider {
        Some(p) if matches!(p, "mise" | "pixi") => {
            let root: PathBuf = meta_opt
                .as_ref()
                .map(|m| PathBuf::from(&m.project_root))
                .or(desired_project_root)
                .unwrap_or_else(|| cwd.to_path_buf());
            let res = match p {
                "mise" => provider::mise_pins(&root),
                _ => provider::pixi_pins(&root),
            };
            Some(match res {
                Ok(list) if p == "mise" => ObservedPins {
                    provider: p.to_string(),
                    state: "ok",
                    entries: list
                        .into_iter()
                        .map(|(name, pin)| PinEntryDto {
                            name,
                            pin: pin.as_str().to_string(),
                        })
                        .collect(),
                    bytes_pinned_count: None,
                    error: None,
                },
                Ok(list) => {
                    let bytes = list
                        .iter()
                        .filter(|(_, pin)| *pin == provider::Pin::Bytes)
                        .count();
                    let entries = list
                        .into_iter()
                        .filter(|(_, pin)| *pin == provider::Pin::Version)
                        .map(|(name, pin)| PinEntryDto {
                            name,
                            pin: pin.as_str().to_string(),
                        })
                        .collect();
                    ObservedPins {
                        provider: p.to_string(),
                        state: "ok",
                        entries,
                        bytes_pinned_count: Some(bytes),
                        error: None,
                    }
                }
                Err(e) => ObservedPins {
                    provider: p.to_string(),
                    state: "unknown",
                    entries: Vec::new(),
                    bytes_pinned_count: None,
                    error: Some(e.to_string()),
                },
            })
        }
        _ => None,
    };

    if let Some(meta) = meta_opt.as_ref() {
        recorded.endpoints = build_endpoints(
            sandbox_name,
            meta,
            recorded.topology,
            observed_keeper.state == "healthy",
            &services,
        );
    }

    Ok(StatusView {
        schema_version: STATUS_SCHEMA_VERSION,
        sandbox: sandbox_name.to_string(),
        desired,
        recorded,
        observed: ObservedStatus {
            keeper: observed_keeper,
            env_drift,
            manifest_drift,
            services,
            attention: observed_attention,
            tools_drift,
            agent_drift,
            pins,
        },
        next_steps: None,
        wait: None,
    })
}

fn build_endpoints(
    sandbox_name: &str,
    meta: &Meta,
    topology: &'static str,
    keeper_healthy: bool,
    services: &ObservedServices,
) -> Vec<EndpointDto> {
    let reachability = if !keeper_healthy {
        "not_running"
    } else {
        match topology {
            "private_namespace" => "namespace_local_via_ssh_tunnel",
            "shared_loopback" => "host_loopback",
            _ => "unknown",
        }
    };
    let make_tunnel = |port: u16| -> Option<String> {
        if topology == "private_namespace" {
            Some(format!(
                "ssh -L <local>:127.0.0.1:{port} -N {sandbox_name}.devcroft"
            ))
        } else {
            None
        }
    };
    let service_obs = |svc_name: &str| -> (Option<String>, Option<&'static str>) {
        match services.entries.iter().find(|e| e.name == svc_name) {
            Some(entry) => (Some(entry.health.to_string()), Some(entry.readiness)),
            None if services.state == "unreachable" => {
                (Some("not_started".to_string()), Some("unknown"))
            }
            None => (Some("unknown".to_string()), Some("unknown")),
        }
    };

    let mut out: Vec<EndpointDto> = Vec::new();
    let mut covered_ports: Vec<u16> = Vec::new();

    // 1. Prefer rich `service_port_bindings` recorded by `up_process`, falling
    // back to legacy `allocations` + `service_ports` for older `meta.json`.
    if !meta.service_port_bindings.is_empty() {
        for b in &meta.service_port_bindings {
            let (service_health, service_readiness) = service_obs(&b.service);
            covered_ports.push(b.port);
            out.push(EndpointDto {
                port: b.port,
                source: b.source.clone(),
                service: Some(b.service.clone()),
                var: b.var.clone(),
                reachability,
                listener: "not_probed",
                service_health,
                service_readiness,
                tunnel_hint: make_tunnel(b.port),
            });
        }
    } else {
        for a in &meta.allocations {
            let (service_health, service_readiness) = service_obs(&a.service);
            covered_ports.push(a.port);
            out.push(EndpointDto {
                port: a.port,
                source: "allocated".to_string(),
                service: Some(a.service.clone()),
                var: Some(a.var.clone()),
                reachability,
                listener: "not_probed",
                service_health,
                service_readiness,
                tunnel_hint: make_tunnel(a.port),
            });
        }
        for &port in &meta.service_ports {
            if !covered_ports.contains(&port) {
                covered_ports.push(port);
                out.push(EndpointDto {
                    port,
                    source: "service_port".to_string(),
                    service: None,
                    var: None,
                    reachability,
                    listener: "not_probed",
                    service_health: None,
                    service_readiness: None,
                    tunnel_hint: make_tunnel(port),
                });
            }
        }
    }

    // 2. Declared `[network] ports` not already represented by a service binding.
    for &port in &meta.declared_ports {
        if !covered_ports.contains(&port) {
            covered_ports.push(port);
            out.push(EndpointDto {
                port,
                source: "declared_port".to_string(),
                service: None,
                var: None,
                reachability,
                listener: "not_probed",
                service_health: None,
                service_readiness: None,
                tunnel_hint: make_tunnel(port),
            });
        }
    }

    out.sort_by(|a, b| a.port.cmp(&b.port).then_with(|| a.service.cmp(&b.service)));
    out
}

/// Evaluates whether a [`StatusView`] has reached a terminal readiness wait
/// outcome (`add-ux-diagnostics-phase3` D2). Returns `None` while waiting
/// should continue.
pub fn evaluate_wait_outcome(view: &StatusView) -> Option<(WaitOutcome, String)> {
    if view.observed.services.state == "none" && view.recorded.declared_services.is_empty() {
        return Some((
            WaitOutcome::NoServices,
            "sandbox declares no services".to_string(),
        ));
    }
    if view.observed.keeper.state != "healthy" {
        return Some((
            WaitOutcome::SupervisorUnreachable,
            format!(
                "keeper is {}; service supervisor cannot be reached",
                view.observed.keeper.state
            ),
        ));
    }
    if view.observed.services.state == "unreachable" {
        return None;
    }

    let entries = &view.observed.services.entries;
    if entries.is_empty() {
        return None;
    }

    let failed: Vec<&str> = entries
        .iter()
        .filter(|e| matches!(e.health, "failed" | "skipped"))
        .map(|e| e.name.as_str())
        .collect();
    if !failed.is_empty() {
        return Some((
            WaitOutcome::Failed,
            format!("service(s) failed: {}", failed.join(", ")),
        ));
    }

    let all_started = entries
        .iter()
        .all(|e| matches!(e.health, "running" | "exited"));
    if !all_started {
        return None;
    }

    if entries.iter().any(|e| e.readiness == "not_ready") {
        return None;
    }
    if entries.iter().any(|e| e.readiness == "ready") {
        return Some((
            WaitOutcome::Ready,
            "all services are running and readiness probes passed".to_string(),
        ));
    }
    Some((
        WaitOutcome::StartedNoProbe,
        "all services are running; none declare a readiness probe".to_string(),
    ))
}

/// Polls `probe` until [`evaluate_wait_outcome`] reaches a terminal outcome or
/// `timeout` elapses (`add-ux-diagnostics-phase3` D2).
pub fn wait_for_services_with(
    timeout: Duration,
    poll_interval: Duration,
    mut probe: impl FnMut() -> Result<StatusView, StatusError>,
) -> Result<(StatusView, WaitOutcome), StatusError> {
    let started = std::time::Instant::now();
    loop {
        let mut view = probe()?;
        if let Some((outcome, detail)) = evaluate_wait_outcome(&view) {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            view.wait = Some(WaitSummary {
                outcome: outcome.as_str(),
                elapsed_ms,
                timeout_secs: timeout.as_secs(),
                detail,
            });
            return Ok((view, outcome));
        }
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            let (outcome, detail) = if view.observed.services.state == "unreachable" {
                (
                    WaitOutcome::SupervisorUnreachable,
                    view.observed
                        .services
                        .supervisor_error
                        .clone()
                        .unwrap_or_else(|| "service supervisor remained unreachable".to_string()),
                )
            } else {
                let waiting: Vec<String> = view
                    .observed
                    .services
                    .entries
                    .iter()
                    .filter(|e| {
                        !matches!(e.health, "running" | "exited") || e.readiness == "not_ready"
                    })
                    .map(|e| format!("{} ({}, {})", e.name, e.health, e.readiness))
                    .collect();
                (
                    WaitOutcome::Timeout,
                    format!(
                        "timed out after {}s waiting for: {}",
                        timeout.as_secs(),
                        if waiting.is_empty() {
                            "services".to_string()
                        } else {
                            waiting.join(", ")
                        }
                    ),
                )
            };
            view.wait = Some(WaitSummary {
                outcome: outcome.as_str(),
                elapsed_ms: elapsed.as_millis() as u64,
                timeout_secs: timeout.as_secs(),
                detail,
            });
            return Ok((view, outcome));
        }
        let remaining = timeout.saturating_sub(elapsed);
        std::thread::sleep(poll_interval.min(remaining));
    }
}

/// Computes ordered, target-valid next-step recommendations strictly from
/// `view` (`add-ux-diagnostics-phase2` D2).
///
/// Every emitted command is an existing `devcroft` command valid for
/// `view.sandbox`. Whenever a recreate applies, a read-only `up --plan
/// --recreate` preflight precedes `up --recreate`, which is labeled
/// `destructive_validate_first` rather than safe.
pub fn recommend_next_steps(view: &StatusView) -> Vec<NextStep> {
    let mut steps = Vec::new();
    let name = &view.sandbox;

    let push_unique = |steps: &mut Vec<NextStep>, step: NextStep| {
        if !steps.iter().any(|s| s.command == step.command) {
            steps.push(step);
        }
    };

    // 1. Missing or invalid manifest: never suggest `up` or `up --recreate`.
    if view.desired.state != "present" {
        if view.observed.keeper.state == "healthy" {
            push_unique(
                &mut steps,
                NextStep {
                    command: format!("devcroft down {name}"),
                    reason: format!(
                        "manifest is {} while the keeper is still running; stop the sandbox before fixing or removing it",
                        view.desired.state
                    ),
                    safety: "destructive_validate_first",
                },
            );
        } else if view.recorded.state != "absent" {
            push_unique(
                &mut steps,
                NextStep {
                    command: format!("devcroft rm {name}"),
                    reason: format!(
                        "manifest is {} and the sandbox is not running; remove abandoned state if no longer needed",
                        view.desired.state
                    ),
                    safety: "destructive_validate_first",
                },
            );
        }
        push_unique(
            &mut steps,
            NextStep {
                command: format!("devcroft status {name} --json"),
                reason: "inspect full recorded and observed state while fixing the manifest"
                    .to_string(),
                safety: "read_only",
            },
        );
        return steps;
    }

    // 2. Unreadable recorded meta.json: inspect via static plan first.
    if view.recorded.state == "unreadable" {
        push_unique(
            &mut steps,
            NextStep {
                command: format!("devcroft up --plan {name}"),
                reason: "recorded meta.json is unreadable; preview static startup plan before taking action".to_string(),
                safety: "read_only",
            },
        );
        push_unique(
            &mut steps,
            NextStep {
                command: format!("devcroft logs {name}"),
                reason: "inspect keeper logs for recent errors".to_string(),
                safety: "read_only",
            },
        );
        return steps;
    }

    // 3. Keeper observation state.
    match view.observed.keeper.state {
        "unknown" => {
            push_unique(
                &mut steps,
                NextStep {
                    command: format!("devcroft logs {name}"),
                    reason: "keeper status probe timed out or failed; inspect keeper logs"
                        .to_string(),
                    safety: "read_only",
                },
            );
            push_unique(
                &mut steps,
                NextStep {
                    command: format!("devcroft down {name}"),
                    reason: "stop an unresponsive keeper cleanly before restarting".to_string(),
                    safety: "destructive_validate_first",
                },
            );
            return steps;
        }
        "not_running" => {
            push_unique(
                &mut steps,
                NextStep {
                    command: format!("devcroft up --plan {name}"),
                    reason: "preview static grants, trust state, and prerequisites before starting"
                        .to_string(),
                    safety: "read_only",
                },
            );
            if view.recorded.trust_state != Some("trusted") {
                push_unique(
                    &mut steps,
                    NextStep {
                        command: format!("devcroft trust --sandbox {name}"),
                        reason:
                            "approve the current devcroft.toml SHA-256 if this checkout is trusted"
                                .to_string(),
                        safety: "non_destructive",
                    },
                );
            }
            push_unique(
                &mut steps,
                NextStep {
                    command: format!("devcroft up {name}"),
                    reason: "start the sandbox".to_string(),
                    safety: "non_destructive",
                },
            );
            return steps;
        }
        "stale" => {
            push_unique(
                &mut steps,
                NextStep {
                    command: format!("devcroft up --plan {name}"),
                    reason: "preview recovery plan for stale keeper state".to_string(),
                    safety: "read_only",
                },
            );
            push_unique(
                &mut steps,
                NextStep {
                    command: format!("devcroft up {name}"),
                    reason: "clear stale pid/socket state and start a fresh keeper".to_string(),
                    safety: "non_destructive",
                },
            );
            return steps;
        }
        _ => {}
    }

    // 4. Healthy keeper: surface service failures, drift, and attention first.
    if view.observed.services.state == "unreachable" {
        push_unique(
            &mut steps,
            NextStep {
                command: format!("devcroft logs {name}"),
                reason: "service supervisor is unreachable; inspect keeper and service logs"
                    .to_string(),
                safety: "read_only",
            },
        );
    }
    for svc in &view.observed.services.entries {
        if matches!(svc.health, "failed" | "skipped" | "not_started") {
            push_unique(
                &mut steps,
                NextStep {
                    command: format!("devcroft logs {name} --service {}", svc.name),
                    reason: format!(
                        "service `{}` is {} — inspect its attributed logs",
                        svc.name, svc.health_label
                    ),
                    safety: "read_only",
                },
            );
        }
    }

    let manifest_changed = view.observed.manifest_drift.state == "changed";
    let env_stale = view.observed.env_drift.state == "stale";
    let tools_stale = view
        .observed
        .tools_drift
        .as_ref()
        .is_some_and(|d| d.state == "stale");
    let provider_changed = view
        .recorded
        .provider
        .as_deref()
        .zip(view.desired.provider.as_deref())
        .is_some_and(|(rec, des)| rec != des);

    if manifest_changed {
        push_unique(
            &mut steps,
            NextStep {
                command: format!("devcroft policy --diff {name}"),
                reason:
                    "manifest changed on disk; inspect policy diff between recorded and desired"
                        .to_string(),
                safety: "read_only",
            },
        );
        if view.recorded.trust_state == Some("trusted") {
            push_unique(
                &mut steps,
                NextStep {
                    command: format!("devcroft trust --sandbox {name}"),
                    reason: "re-approve the edited devcroft.toml before recreating".to_string(),
                    safety: "non_destructive",
                },
            );
        }
    }

    if manifest_changed || env_stale || tools_stale || provider_changed {
        let mut causes = Vec::new();
        if manifest_changed {
            causes.push("manifest changed");
        }
        if provider_changed {
            causes.push("provider changed");
        }
        if env_stale {
            causes.push("environment stale");
        }
        if tools_stale {
            causes.push("tools layer stale");
        }
        let cause_list = causes.join(", ");
        push_unique(
            &mut steps,
            NextStep {
                command: format!("devcroft up --plan {name} --recreate"),
                reason: format!(
                    "{cause_list}; validate recreate prerequisites statically before stopping active sessions"
                ),
                safety: "read_only",
            },
        );
        push_unique(
            &mut steps,
            NextStep {
                command: format!("devcroft up {name} --recreate"),
                reason: format!(
                    "apply updates ({cause_list}); stops active sessions (run `--plan` first)"
                ),
                safety: "destructive_validate_first",
            },
        );
    }

    if let Some(st) = &view.observed.agent_drift {
        if st.stale {
            push_unique(
                &mut steps,
                NextStep {
                    command: format!("devcroft up --plan {name} --recreate --agent-upgrade"),
                    reason: "recorded agent recipe changed; preview upgrade plan before recreating"
                        .to_string(),
                    safety: "read_only",
                },
            );
            push_unique(
                &mut steps,
                NextStep {
                    command: st.upgrade_command.clone(),
                    reason: "upgrade the sandbox's recorded agent recipe (stops active sessions)"
                        .to_string(),
                    safety: "destructive_validate_first",
                },
            );
        }
        if st.default_differs {
            push_unique(
                &mut steps,
                NextStep {
                    command: st.adopt_default_command.clone(),
                    reason: "adopt the updated global [agent] default (stops active sessions)"
                        .to_string(),
                    safety: "destructive_validate_first",
                },
            );
        }
    }

    if view.observed.attention.state == "raised" {
        push_unique(
            &mut steps,
            NextStep {
                command: format!("devcroft shell {name}"),
                reason: "agent requested human attention; attach to inspect or respond".to_string(),
                safety: "non_destructive",
            },
        );
    }

    if steps.is_empty() {
        push_unique(
            &mut steps,
            NextStep {
                command: format!("devcroft shell {name}"),
                reason: "sandbox is healthy and up to date; open an interactive shell".to_string(),
                safety: "non_destructive",
            },
        );
    }

    steps
}

fn provider_stale_noun(provider: &str) -> &'static str {
    match provider {
        "nix" => "flake",
        "mise" => "mise.toml/.mise.toml or a consumed input",
        "pixi" => "pixi manifest, lock, config or an activation script",
        "devbox" => "devbox.json/devbox.lock",
        "devenv" => "devenv definition",
        "swift" => "Swift package",
        _ => "flox manifest",
    }
}

fn recorded_status_from_meta(meta: &Meta, paths: &StatePaths) -> RecordedStatus {
    let isolation = if meta.resolved_backend == "process" {
        "process".to_string()
    } else {
        format!("hardened ({})", meta.resolved_backend)
    };
    let trust_state = meta.trust_state.map(|t| match t {
        crate::trust::TrustState::Trusted => "trusted",
        crate::trust::TrustState::Untrusted => "untrusted",
    });
    let runtime_shell = meta.base_runtime.as_ref().is_some_and(|r| {
        r.entries
            .iter()
            .any(|e| e.lookup == "/bin/sh" && e.provenance.kind() == "runtime")
    });
    let base_runtime = meta.base_runtime.as_ref().map(|r| {
        let counts = r
            .counts()
            .into_iter()
            .map(|(k, n)| (k.to_string(), n))
            .collect();
        let host_entries = r
            .host_entries()
            .map(|e| HostRuntimeEntryDto {
                name: e.name.clone(),
                lookup: e.lookup.clone(),
                path: e.provenance.path().unwrap_or_default().to_string(),
            })
            .collect();
        BaseRuntimeDto {
            counts,
            host_entries,
        }
    });
    let agent = match &meta.agent_state {
        AgentMetaState::Unset => None,
        AgentMetaState::Disabled => Some(RecordedAgentDto {
            state: "disabled",
            recipe: None,
            resolved_version: None,
            source: None,
            selection_provenance: None,
            auth_mode: None,
        }),
        AgentMetaState::Selected(rec) => Some(RecordedAgentDto {
            state: "selected",
            recipe: Some(rec.recipe.clone()),
            resolved_version: Some(rec.resolved_version.clone()),
            source: Some(rec.source.clone()),
            selection_provenance: Some(rec.selection_provenance.clone()),
            auth_mode: Some(rec.auth_mode.clone()),
        }),
    };
    let tools = meta.tools.as_ref().map(|t| RecordedToolsDto {
        path: t.path.clone(),
        provider: t.provider.clone(),
        source: t.source.clone(),
        shadowed: t.shadowed.clone(),
    });
    let brew = meta.brew_prefix.as_ref().map(|prefix| {
        let kegs = crate::brew_prefix::installed(Path::new(prefix));
        let by_hook =
            crate::brew_prefix::read_hook_record(&paths.root.join(crate::brew_prefix::HOOK_RECORD));
        let keg_dtos = kegs
            .into_iter()
            .map(|keg| {
                let installed_by = if by_hook.contains(&keg) {
                    "a lifecycle hook"
                } else {
                    "unknown"
                };
                BrewKegDto {
                    name: keg.0,
                    version: keg.1,
                    installed_by,
                }
            })
            .collect();
        RecordedBrewDto {
            prefix: prefix.clone(),
            kegs: keg_dtos,
        }
    });

    let topology = match meta.network_isolated {
        Some(true) => "private_namespace",
        Some(false) => "shared_loopback",
        None => "unknown",
    };

    RecordedStatus {
        state: "present",
        error: None,
        project_root: Some(meta.project_root.clone()),
        provider: meta.provider.clone(),
        isolation: Some(isolation),
        resolved_backend: Some(meta.resolved_backend.clone()),
        trust_state,
        manifest_sha256: meta.manifest_sha256.clone(),
        not_applied: meta
            .not_applied
            .iter()
            .map(|na| NotAppliedDto {
                key: na.key.clone(),
                summary: na.summary.clone(),
            })
            .collect(),
        manifest_visibility: meta.manifest_visibility.clone(),
        declared_services: meta.declared_services.clone(),
        allocations: meta
            .allocations
            .iter()
            .map(|a| AllocationDto {
                service: a.service.clone(),
                var: a.var.clone(),
                port: a.port,
            })
            .collect(),
        topology,
        endpoints: Vec::new(),
        runtime_generation: meta.runtime_generation,
        runtime_shell,
        base_runtime,
        sandbox_identity: meta.sandbox_identity.as_ref().map(ToString::to_string),
        session_locale: meta.session_locale.as_ref().map(ToString::to_string),
        credentials: meta.credentials.clone(),
        brokers: meta
            .brokers
            .iter()
            .map(|b| BrokerRefDto {
                env: b.env.clone(),
                host: b.host.clone(),
            })
            .collect(),
        agent,
        tools,
        brew,
    }
}

fn observed_services_from_report(report: &crate::services::ServicesReport) -> ObservedServices {
    if report.is_empty() {
        return ObservedServices {
            state: "none",
            entries: Vec::new(),
            supervisor_error: None,
        };
    }
    let entries: Vec<ObservedServiceDto> = report
        .states
        .iter()
        .map(|s| {
            let (health, exit_code) = match s.health {
                crate::services::ServiceHealth::Running => ("running", None),
                crate::services::ServiceHealth::Exited => ("exited", Some(0)),
                crate::services::ServiceHealth::Failed { exit_code } => ("failed", Some(exit_code)),
                crate::services::ServiceHealth::Pending => ("pending", None),
                crate::services::ServiceHealth::Skipped => ("skipped", None),
                crate::services::ServiceHealth::NotStarted => ("not_started", None),
            };
            let readiness = match s.ready {
                Some(true) => "ready",
                Some(false) => "not_ready",
                None => "no_probe",
            };
            ObservedServiceDto {
                name: s.name.clone(),
                health,
                health_label: s.health.label(),
                exit_code,
                pid: if s.health == crate::services::ServiceHealth::Running {
                    s.pid
                } else {
                    None
                },
                readiness,
            }
        })
        .collect();
    let state = if report.supervisor_error.is_some() {
        "unreachable"
    } else if report.states.iter().any(|s| s.health.is_failure()) {
        "degraded"
    } else {
        "ok"
    };
    ObservedServices {
        state,
        entries,
        supervisor_error: report.supervisor_error.clone(),
    }
}

/// Keeper health, uptime, session count, environment staleness, and
/// degraded capabilities for one sandbox (lifecycle spec: "Status and
/// logs").
pub fn status(manifest: &Manifest) -> Result<SandboxStatus, StatusError> {
    // An unknown provider is deliberately not a `status` failure -- it only
    // makes staleness unknowable, which is what `None` means below. That was
    // already the behaviour (`is_stale(..).ok()` swallowed the error); it is
    // now explicit rather than incidental.
    let provider = provider::ProviderKind::from_name(&manifest.env.provider).ok();
    status_with_provider(
        manifest,
        provider.as_ref().map(|p| p as &dyn provider::ProviderEntry),
    )
}

/// `status`, with the provider supplied rather than looked up from the
/// manifest.
///
/// The `status` counterpart to `up_with_provider`, and it exists because the
/// seam was asymmetric without it: a test could inject a provider into `up`,
/// have its fingerprint recorded in `meta.json`, and then watch `status`
/// re-derive a *different* provider from `manifest.env.provider` and compare
/// against that instead. The row's own fingerprint was honoured going in and
/// ignored coming out, so staleness could not be asserted for any injected
/// row at all.
///
/// `None` means "no provider to ask", which yields `env_stale: None` --
/// unknown, as distinct from fresh or stale.
pub fn status_with_provider(
    manifest: &Manifest,
    provider: Option<&dyn provider::ProviderEntry>,
) -> Result<SandboxStatus, StatusError> {
    let paths = StatePaths::new(&manifest.sandbox.name)?;

    let keeper = keeper_status(&paths).map_err(|e| StatusError::Keeper(e.to_string()))?;

    let meta = state::read_meta(&paths.meta)?;
    let env_stale = meta.as_ref().and_then(|meta| {
        let provider = provider?;
        provider
            .fingerprint(Path::new(&meta.project_root))
            .ok()
            .map(|current| current != meta.env_fingerprint)
    });
    // Queried before `meta` is consumed below, since the socket lives
    // under the project root `meta` records — the sandbox's own state
    // dir is baseline-denied and holds nothing about services.
    //
    // Reconciled against `meta.declared_services` rather than reported
    // raw: the live answer can only describe services the supervisor
    // accepted, so on its own it reports a missing service — or a
    // supervisor that died taking all of them with it — as simply
    // nothing at all. That is the silent failure the `services` spec
    // forbids.
    let services = meta
        .as_ref()
        .map(|meta| {
            let socket =
                crate::services::socket_path(Path::new(&meta.project_root), &manifest.sandbox.name);
            crate::services::reconcile(
                &meta.declared_services,
                crate::services::supervisor().query(&socket),
            )
        })
        .filter(|r| !r.is_empty());

    let allocations = meta
        .as_ref()
        .map(|meta| meta.allocations.clone())
        .unwrap_or_default();
    let attention = attention(
        meta.as_ref().map(|meta| meta.project_root.as_str()),
        &manifest.sandbox.name,
    );
    let base_runtime = meta.as_ref().and_then(|meta| meta.base_runtime.clone());
    let runtime_generation = meta.as_ref().and_then(|meta| meta.runtime_generation);
    let sandbox_identity = meta.as_ref().and_then(|meta| meta.sandbox_identity.clone());
    let session_locale = meta.as_ref().and_then(|meta| meta.session_locale.clone());
    let trust_state = meta.as_ref().and_then(|meta| meta.trust_state);
    let manifest_sha256 = meta.as_ref().and_then(|meta| meta.manifest_sha256.clone());
    let current_manifest_sha256 = meta.as_ref().and_then(|meta| {
        crate::config::load_verified_at(Path::new(&meta.project_root))
            .ok()
            .map(|l| l.sha256)
    });
    let manifest_matches_disk = manifest_sha256
        .as_deref()
        .zip(current_manifest_sha256.as_deref())
        .map(|(rec, cur)| rec == cur);
    let not_applied = meta
        .as_ref()
        .map(|meta| meta.not_applied.clone())
        .unwrap_or_default();
    let manifest_visibility = meta
        .as_ref()
        .and_then(|meta| meta.manifest_visibility.clone());
    let runtime_shell = base_runtime.as_ref().is_some_and(|r| {
        r.entries
            .iter()
            .any(|e| e.lookup == "/bin/sh" && e.provenance.kind() == "runtime")
    });
    let isolation = meta.map(|meta| meta.resolved_backend);

    let degraded = policy::detect_degraded(&policy::compile(manifest));

    Ok(SandboxStatus {
        name: manifest.sandbox.name.clone(),
        keeper,
        env_stale,
        degraded,
        isolation,
        services,
        allocations,
        attention,
        base_runtime,
        runtime_generation,
        sandbox_identity,
        runtime_shell,
        session_locale,
        trust_state,
        manifest_sha256,
        current_manifest_sha256,
        manifest_matches_disk,
        not_applied,
        manifest_visibility,
    })
}

/// The sandbox's attention, read from the report `devcroft agent` writes
/// beside its home (`fleet::report`'s rule): in the project's artifact
/// directory, which the sandbox can already write, so raising it needs no
/// grant. Nothing recorded, no project root, nothing to read.
fn attention(project_root: Option<&str>, name: &str) -> Attention {
    let Some(root) = project_root else {
        return Ok(None);
    };
    crate::fleet::report::read(&crate::fleet::report::path(Path::new(root), name))
        .map(|report| report.and_then(|r| r.attention))
}

/// Maximum bytes read from the tail of a single log file for `logs`
/// (`add-ux-diagnostics` D2): bounds memory even on oversized logs.
pub const MAX_LOG_READ_BYTES: usize = 4 * 1024 * 1024;

/// Result of a bounded log snapshot (`logs` or `logs --service`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogSnapshot {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

/// Errors returned by [`logs_service_snapshot`], mapped to the error contract.
#[derive(Debug)]
pub enum LogsError {
    /// Unknown or invalid service name (exit 2).
    Config(String),
    /// Filesystem / state I/O error (exit 1).
    State(io::Error),
    /// Missing sandbox state or service log (exit 5).
    Keeper(String),
}

impl LogsError {
    pub fn exit_code(&self) -> i32 {
        match self {
            LogsError::Config(_) => 2,
            LogsError::State(_) => 1,
            LogsError::Keeper(_) => 5,
        }
    }
}

impl From<io::Error> for LogsError {
    fn from(e: io::Error) -> Self {
        LogsError::State(e)
    }
}

impl fmt::Display for LogsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LogsError::Config(msg) => write!(f, "config: {msg}"),
            LogsError::State(e) => write!(f, "state: {e}"),
            LogsError::Keeper(msg) => write!(f, "keeper: {msg}"),
        }
    }
}

impl std::error::Error for LogsError {}

/// Reads at most `max_bytes` from the tail of `path`. When the file exceeds
/// `max_bytes`, seeks to the trailing window and advances past the first
/// newline so the returned slice begins on a complete line boundary.
pub(crate) fn read_tail_bounded(path: &Path, max_bytes: usize) -> io::Result<(Vec<u8>, bool)> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len <= max_bytes as u64 {
        let mut buf = Vec::with_capacity(len as usize);
        file.read_to_end(&mut buf)?;
        return Ok((buf, false));
    }

    let offset = len.saturating_sub(max_bytes as u64);
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::with_capacity(max_bytes);
    file.take(max_bytes as u64).read_to_end(&mut buf)?;
    if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
        return Ok((buf[pos + 1..].to_vec(), true));
    }
    Ok((buf, true))
}

/// Strips ANSI CSI (`ESC [ ...`) escape sequences from `s` for attribution
/// inspection only, leaving emitted raw bytes untouched.
fn strip_ansi_csi(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        let rest = &s[i..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Strips an optional leading process-compose / ISO timestamp prefix such as
/// `26-09-01 12:00:00.123 ` or `2026-09-01T12:00:00Z ` from `s`.
fn strip_leading_timestamp(s: &str) -> &str {
    let s = s.trim_start();
    let bytes = s.as_bytes();
    // Match `YY-MM-DD` or `YYYY-MM-DD` followed by space/`T` and `HH:MM:SS`.
    let date_len = if bytes.len() >= 10
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        10
    } else if bytes.len() >= 8
        && bytes[0..2].iter().all(u8::is_ascii_digit)
        && bytes[2] == b'-'
        && bytes[3..5].iter().all(u8::is_ascii_digit)
        && bytes[5] == b'-'
        && bytes[6..8].iter().all(u8::is_ascii_digit)
    {
        8
    } else {
        return s;
    };

    if bytes.len() <= date_len || (bytes[date_len] != b' ' && bytes[date_len] != b'T') {
        return s;
    }
    let after_sep = &s[date_len + 1..];
    let tb = after_sep.as_bytes();
    if tb.len() < 8
        || !tb[0..2].iter().all(u8::is_ascii_digit)
        || tb[2] != b':'
        || !tb[3..5].iter().all(u8::is_ascii_digit)
        || tb[5] != b':'
        || !tb[6..8].iter().all(u8::is_ascii_digit)
    {
        return s;
    }
    let mut end = 8;
    while end < tb.len() && !tb[end].is_ascii_whitespace() {
        end += 1;
    }
    after_sep[end..].trim_start()
}

/// Checks whether a structured logfmt token `process=<service>` or
/// `process="<service>"` appears outside quoted string values.
fn has_logfmt_process_token(s: &str, service: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut in_quotes = false;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if in_quotes {
                if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_quotes = false;
                }
                i += 1;
                continue;
            }
            if b == b'"' {
                in_quotes = true;
                i += 1;
                continue;
            }
            if b.is_ascii_whitespace() {
                break;
            }
            i += 1;
        }
        let token = &s[start..i];
        if let Some(val) = token.strip_prefix("process=") {
            let unquoted = val
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(val);
            if unquoted == service {
                return true;
            }
        }
    }
    false
}

/// Returns `true` only when `line` carries a verified process-compose
/// attribution marker for `service` (`add-ux-diagnostics` D2):
/// - `<service> | ...` (optionally after a leading timestamp)
/// - `[<service>] ...` (optionally after a leading timestamp)
/// - structured logfmt field `process=<service>` / `process="<service>"`
///
/// Substring mentions of `service` inside another service's message body do
/// not match.
pub fn line_attributed_to_service(line: &[u8], service: &str) -> bool {
    if service.is_empty() {
        return false;
    }
    let lossy = String::from_utf8_lossy(line);
    let cleaned = strip_ansi_csi(&lossy);
    let rest = strip_leading_timestamp(&cleaned);

    // 1. `<service><spaces>| ...`
    if let Some((before_pipe, _after)) = rest.split_once('|') {
        let candidate = before_pipe.trim();
        if candidate == service {
            return true;
        }
        // If this line already has a pipe attribution to a DIFFERENT service,
        // do not let a `process=<service>` inside its body steal attribution.
        if !candidate.is_empty() && !candidate.chars().any(char::is_whitespace) {
            return false;
        }
    }

    // 2. `[<service>]` followed by whitespace or end-of-line
    if let Some(after_open) = rest.strip_prefix('[')
        && let Some((bracketed, tail)) = after_open.split_once(']')
        && (tail.is_empty() || tail.starts_with(char::is_whitespace))
    {
        return bracketed.trim() == service;
    }

    // 3. Structured logfmt `process=<service>` / `process="<service>"`
    has_logfmt_process_token(rest, service)
}

/// Filters `raw` service log bytes to lines verified to belong to `service`
/// and applies an optional trailing line cap.
pub(crate) fn filter_service_log_bytes(
    raw: &[u8],
    service: &str,
    tail_lines: Option<usize>,
) -> Vec<u8> {
    let trimmed = raw.strip_suffix(b"\n").unwrap_or(raw);
    if trimmed.is_empty() {
        return Vec::new();
    }
    let matched: Vec<&[u8]> = trimmed
        .split(|&b| b == b'\n')
        .filter(|line| line_attributed_to_service(line, service))
        .collect();
    if matched.is_empty() {
        return Vec::new();
    }
    let slice = match tail_lines {
        None => &matched[..],
        Some(n) => {
            let start = matched.len().saturating_sub(n);
            &matched[start..]
        }
    };
    let mut out = slice.join(&b'\n');
    if !out.is_empty() {
        out.push(b'\n');
    }
    out
}

/// The keeper log tail: session spawn/exit records with timestamps
/// (connection.rs logs these to its own stdout/stderr, which `up`
/// redirects to this file). `tail_lines` limits to the last N lines;
/// `None` returns everything within [`MAX_LOG_READ_BYTES`].
pub fn logs(sandbox_name: &str, tail_lines: Option<usize>) -> io::Result<String> {
    let bytes = logs_bytes(sandbox_name, tail_lines)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Raw log bytes for `sandbox_name` (`support-osc7501-terminal` 2.2):
/// returns exact bytes when piped, allowing TTY output to escape C0/C1
/// terminal controls separately without altering the stored log or piped stream.
pub fn logs_bytes(sandbox_name: &str, tail_lines: Option<usize>) -> io::Result<Vec<u8>> {
    Ok(logs_snapshot(sandbox_name, tail_lines)?.bytes)
}

/// Bounded log snapshot for `sandbox_name` (keeper log plus appended service
/// log, each capped at [`MAX_LOG_READ_BYTES`]).
pub fn logs_snapshot(sandbox_name: &str, tail_lines: Option<usize>) -> io::Result<LogSnapshot> {
    let paths = StatePaths::new(sandbox_name)?;
    let (mut contents, mut truncated) = read_tail_bounded(&paths.log, MAX_LOG_READ_BYTES)?;

    // Service output lives in a second file, because process-compose
    // writes it there (`-L`) rather than to the keeper's stdout. Appended
    // rather than left for the user to find: the `cli` spec requires
    // service output be reachable through `logs`, and a failed service
    // whose reason sits in a file nobody mentions is the silent failure
    // this is all meant to prevent.
    if let Some(meta) = state::read_meta(&paths.meta)?
        && let Ok((service_log, svc_truncated)) = read_tail_bounded(
            &crate::services::log_path(Path::new(&meta.project_root), sandbox_name),
            MAX_LOG_READ_BYTES,
        )
        && service_log.iter().any(|b| !b.is_ascii_whitespace())
    {
        truncated |= svc_truncated;
        contents.extend_from_slice(b"\n--- services ---\n");
        contents.extend_from_slice(&service_log);
    }

    let bytes = match tail_lines {
        None => contents,
        Some(n) => {
            let trimmed = contents.strip_suffix(b"\n").unwrap_or(&contents);
            let lines: Vec<&[u8]> = if trimmed.is_empty() {
                Vec::new()
            } else {
                trimmed.split(|&b| b == b'\n').collect()
            };
            let start = lines.len().saturating_sub(n);
            lines[start..].join(&b'\n')
        }
    };
    Ok(LogSnapshot { bytes, truncated })
}

/// Bounded, verified-attribution snapshot of one declared service's log lines
/// (`add-ux-diagnostics` D2). Refuses undeclared services at layer `config`
/// and never falls back to keeper logs.
pub fn logs_service_snapshot(
    sandbox_name: &str,
    service: &str,
    tail_lines: Option<usize>,
) -> Result<LogSnapshot, LogsError> {
    if service.trim().is_empty() {
        return Err(LogsError::Config(
            "--service requires a non-empty service name".to_string(),
        ));
    }
    let paths = StatePaths::new(sandbox_name)?;
    let Some(meta) = state::read_meta(&paths.meta)? else {
        return Err(LogsError::Keeper(format!(
            "sandbox '{sandbox_name}' has no recorded state; run `devcroft up` first"
        )));
    };
    if !meta.declared_services.iter().any(|s| s == service) {
        let known = if meta.declared_services.is_empty() {
            "it declares no services".to_string()
        } else {
            format!("declared services: {}", meta.declared_services.join(", "))
        };
        return Err(LogsError::Config(format!(
            "service '{service}' is not declared by sandbox '{sandbox_name}' ({known})"
        )));
    }
    let svc_log_path = crate::services::log_path(Path::new(&meta.project_root), sandbox_name);
    let (raw, truncated) = match read_tail_bounded(&svc_log_path, MAX_LOG_READ_BYTES) {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(LogsError::Keeper(format!(
                "no service log found at {} for sandbox '{sandbox_name}'",
                svc_log_path.display()
            )));
        }
        Err(e) => return Err(LogsError::State(e)),
    };
    let bytes = filter_service_log_bytes(&raw, service, tail_lines);
    Ok(LogSnapshot { bytes, truncated })
}

/// Cap on an unterminated partial-line buffer during `logs --follow`
/// (`add-ux-diagnostics-phase3` D3) so memory stays bounded.
pub const MAX_PARTIAL_LINE_BYTES: usize = 1024 * 1024;

static FOLLOW_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn follow_signal_handler(_sig: libc::c_int) {
    FOLLOW_STOP.store(true, std::sync::atomic::Ordering::SeqCst);
}

fn install_follow_signal_handlers() {
    FOLLOW_STOP.store(false, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: `follow_signal_handler` performs only an async-signal-safe
    // `AtomicBool::store`.
    unsafe {
        libc::signal(
            libc::SIGINT,
            follow_signal_handler as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            follow_signal_handler as *const () as libc::sighandler_t,
        );
    }
}

enum FollowPoll {
    Lines(Vec<Vec<u8>>),
    Removed,
}

struct FollowedFile {
    path: PathBuf,
    dev: u64,
    ino: u64,
    offset: u64,
    partial: Vec<u8>,
}

impl FollowedFile {
    fn open_at_end(path: PathBuf) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(&path)?;
        Ok(Self {
            path,
            dev: meta.dev(),
            ino: meta.ino(),
            offset: meta.len(),
            partial: Vec::new(),
        })
    }

    fn poll_lines(&mut self, on_note: &mut dyn FnMut(&str)) -> io::Result<FollowPoll> {
        use std::io::{Read, Seek, SeekFrom};
        use std::os::unix::fs::MetadataExt;

        let meta = match std::fs::metadata(&self.path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(FollowPoll::Removed),
            Err(e) => return Err(e),
        };

        let dev = meta.dev();
        let ino = meta.ino();
        let len = meta.len();

        if (dev, ino) != (self.dev, self.ino) {
            on_note("log recreated; following new file");
            self.dev = dev;
            self.ino = ino;
            self.offset = 0;
            self.partial.clear();
        } else if len < self.offset {
            on_note("log truncated; continuing from start");
            self.offset = 0;
            self.partial.clear();
        }

        if len <= self.offset {
            return Ok(FollowPoll::Lines(Vec::new()));
        }

        let mut file = std::fs::File::open(&self.path)?;
        file.seek(SeekFrom::Start(self.offset))?;
        let to_read = (len - self.offset).min(MAX_LOG_READ_BYTES as u64);
        let mut chunk = Vec::with_capacity(to_read as usize);
        let n = file.take(to_read).read_to_end(&mut chunk)?;
        self.offset += n as u64;

        let mut lines = Vec::new();
        let mut combined = std::mem::take(&mut self.partial);
        combined.extend_from_slice(&chunk);

        let mut start = 0usize;
        for (idx, &b) in combined.iter().enumerate() {
            if b == b'\n' {
                lines.push(combined[start..idx].to_vec());
                start = idx + 1;
            }
        }
        if start < combined.len() {
            let rem = &combined[start..];
            if rem.len() > MAX_PARTIAL_LINE_BYTES {
                on_note("log line exceeded 1 MiB partial buffer; flushing chunk");
                lines.push(rem.to_vec());
            } else {
                self.partial = rem.to_vec();
            }
        }

        Ok(FollowPoll::Lines(lines))
    }
}

/// Streams logs for `sandbox_name` (`add-ux-diagnostics-phase3` D3), starting
/// with a bounded initial snapshot and then following appended complete lines
/// with explicit truncate, inode-recreate, partial-line, invalid-UTF-8, and
/// removed-source semantics.
pub fn follow_logs(
    sandbox_name: &str,
    service: Option<&str>,
    tail_lines: Option<usize>,
    tty_escape: bool,
    out: &mut dyn io::Write,
    err: &mut dyn io::Write,
) -> Result<(), LogsError> {
    let paths = StatePaths::new(sandbox_name)?;

    // Emit initial bounded snapshot and validate sources upfront.
    let (primary_path, secondary_service_path, initial) = match service {
        Some(svc) => {
            let snap = logs_service_snapshot(sandbox_name, svc, tail_lines)?;
            let meta = state::read_meta(&paths.meta)?.ok_or_else(|| {
                LogsError::Keeper(format!("no recorded state for '{sandbox_name}'"))
            })?;
            let svc_path = crate::services::log_path(Path::new(&meta.project_root), sandbox_name);
            (svc_path, None, snap)
        }
        None => {
            let snap = match logs_snapshot(sandbox_name, tail_lines) {
                Ok(s) => s,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Err(LogsError::Keeper(format!(
                        "no keeper log found at {} for sandbox '{sandbox_name}'",
                        paths.log.display()
                    )));
                }
                Err(e) => return Err(LogsError::State(e)),
            };
            let svc_path = state::read_meta(&paths.meta)?
                .map(|m| crate::services::log_path(Path::new(&m.project_root), sandbox_name));
            (paths.log.clone(), svc_path, snap)
        }
    };

    if initial.truncated {
        let _ = writeln!(
            err,
            "devcroft logs: note: log exceeded {} MiB snapshot cap; showing the last complete lines",
            MAX_LOG_READ_BYTES / (1024 * 1024)
        );
    }
    if !initial.bytes.is_empty() {
        let rendered = if tty_escape {
            escape_terminal_controls(&initial.bytes)
        } else {
            initial.bytes
        };
        out.write_all(&rendered)?;
        if !rendered.ends_with(b"\n") {
            out.write_all(b"\n")?;
        }
        out.flush()?;
    }

    let mut primary = FollowedFile::open_at_end(primary_path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            LogsError::Keeper(format!("log source missing for sandbox '{sandbox_name}'"))
        } else {
            LogsError::State(e)
        }
    })?;
    let mut secondary = secondary_service_path
        .as_ref()
        .and_then(|p| FollowedFile::open_at_end(p.clone()).ok());

    install_follow_signal_handlers();

    let emit_line = |line: &[u8], out: &mut dyn io::Write| -> io::Result<()> {
        let mut payload = if tty_escape {
            escape_terminal_controls(line)
        } else {
            line.to_vec()
        };
        payload.push(b'\n');
        out.write_all(&payload)
    };

    while !FOLLOW_STOP.load(std::sync::atomic::Ordering::SeqCst) {
        let mut wrote = false;
        let mut note_err = |msg: &str| {
            let _ = writeln!(err, "devcroft logs: note: {msg}");
        };
        match primary.poll_lines(&mut note_err)? {
            FollowPoll::Removed => {
                let _ = writeln!(
                    err,
                    "devcroft logs: note: log source removed; stopping follow"
                );
                return Ok(());
            }
            FollowPoll::Lines(lines) => {
                for line in lines {
                    if let Some(svc) = service
                        && !line_attributed_to_service(&line, svc)
                    {
                        continue;
                    }
                    emit_line(&line, out)?;
                    wrote = true;
                }
            }
        }

        if service.is_none() {
            if let Some(sec) = secondary.as_mut() {
                match sec.poll_lines(&mut note_err)? {
                    FollowPoll::Removed => {
                        secondary = None;
                    }
                    FollowPoll::Lines(lines) => {
                        for line in lines {
                            emit_line(&line, out)?;
                            wrote = true;
                        }
                    }
                }
            } else if let Some(p) = secondary_service_path.as_ref()
                && p.exists()
                && let Ok(opened) = FollowedFile::open_at_end(p.clone())
            {
                // Start reading from offset 0 when services.log newly appears.
                let mut f = opened;
                f.offset = 0;
                secondary = Some(f);
            }
        }

        if wrote {
            out.flush()?;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    Ok(())
}

/// Escapes every C0 and C1 control character (except `\n` and `\t`), `DEL`,
/// UTF-8 C1 (`U+0080`..=`U+009F`), and raw non-UTF-8 bytes (including raw 8-bit
/// C1 `0x80`..=`0x9f`) as visible `\xNN` sequences so viewing logs on a TTY
/// cannot emit OSC 7501 or any other terminal control sequence.
pub fn escape_terminal_controls(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            let code = ch as u32;
            if ch == '\n' || ch == '\t' {
                out.push(code as u8);
            } else if code < 0x20 || code == 0x7f || (0x80..=0x9f).contains(&code) {
                out.extend_from_slice(format!("\\x{code:02x}").as_bytes());
            } else {
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
        }
        for &b in chunk.invalid() {
            out.extend_from_slice(format!("\\x{b:02x}").as_bytes());
        }
    }
    out
}

/// Every sandbox with existing state (cli spec: "`ps` lists all
/// sandboxes"). Best-effort per entry — one sandbox's keeper being
/// unreachable at query time reports as `Stale` rather than failing the
/// whole listing.
pub fn ps() -> io::Result<Vec<SandboxSummary>> {
    let root = state::data_dir()?;
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };

    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        // Only sandbox-named directories are sandboxes. `_fleet` (fleet
        // state, `fleet_state_dir`) is deliberately not a valid name, so
        // it can neither collide with a sandbox nor be listed as one.
        if !crate::config::is_valid_name(&name) {
            continue;
        }
        let paths = StatePaths::in_dir(entry.path());
        let keeper = keeper_status(&paths).unwrap_or(KeeperStatus::Stale);
        let meta = state::read_meta(&paths.meta)?;
        let declared_services = meta
            .as_ref()
            .map(|m| m.declared_services.clone())
            .unwrap_or_default();
        let project_root = meta.map(|meta| meta.project_root);
        let attention = attention(project_root.as_deref(), &name);
        out.push(SandboxSummary {
            name,
            keeper,
            project_root,
            declared_services,
            attention,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn keeper_status(paths: &StatePaths) -> io::Result<KeeperStatus> {
    match state::health(paths)? {
        Health::None => Ok(KeeperStatus::None),
        Health::Stale(_) => Ok(KeeperStatus::Stale),
        Health::Healthy(_) => {
            let result = query_keeper(paths)?;
            Ok(KeeperStatus::Healthy {
                uptime_secs: result.uptime_secs,
                session_count: result.sessions.len(),
            })
        }
    }
}

fn query_keeper(paths: &StatePaths) -> io::Result<QueryResult> {
    let mut stream = UnixStream::connect(&paths.socket)?;
    stream.set_read_timeout(Some(KEEPER_QUERY_TIMEOUT))?;
    stream.set_write_timeout(Some(KEEPER_QUERY_TIMEOUT))?;
    protocol::write_frame(&mut stream, &Frame::Query)?;
    match protocol::read_frame(&mut stream)? {
        Frame::QueryResult(result) => Ok(result),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected response to Query: {other:?}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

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
            "dcss-{:08x}-{}",
            hasher.finish() as u32,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        StatePaths::in_dir(root)
    }

    #[test]
    fn keeper_status_is_none_without_a_pidfile() {
        let paths = tempdir("keeper-status-none");
        assert_eq!(keeper_status(&paths).unwrap(), KeeperStatus::None);
    }

    #[test]
    fn keeper_status_is_stale_when_pid_dead() {
        let paths = tempdir("keeper-status-stale");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        child.wait().unwrap();
        // Written directly, not via `state::write_pidfile`: that function
        // reads the *live* process's start time, which a pid already
        // dead by this point has none of — production code never calls
        // it on a pid it hasn't just spawned. A fabricated start time
        // simulates "this file was written by an earlier `up`, and the
        // process it named is gone by the time something checks now",
        // which is the scenario this test is actually about.
        std::fs::write(&paths.pidfile, format!("{pid} 1")).unwrap();

        assert_eq!(keeper_status(&paths).unwrap(), KeeperStatus::Stale);
    }

    #[test]
    fn logs_returns_full_contents_and_tail() {
        let paths = tempdir("logs-tail");
        std::fs::write(&paths.log, "line1\nline2\nline3\n").unwrap();

        // logs() re-derives paths from $HOME via StatePaths::new, so
        // exercise the tail-slicing logic directly against a file we
        // control instead (integration tests cover the real thing).
        let contents = std::fs::read_to_string(&paths.log).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 3);
        let start = lines.len().saturating_sub(2);
        assert_eq!(lines[start..].join("\n"), "line2\nline3");
    }

    #[test]
    fn ps_lists_sandboxes_sorted_with_project_root() {
        let root = std::env::temp_dir().join(format!(
            "devcroft-lifecycle-ps-test-data-dir-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for name in ["zeta", "alpha"] {
            let sandbox_root = root.join(name);
            std::fs::create_dir_all(&sandbox_root).unwrap();
            let paths = StatePaths::in_dir(sandbox_root);
            state::write_meta(
                &paths.meta,
                &state::Meta {
                    mise_object_id: None,
                    pixi_object_id: None,
                    project_root: format!("/proj/{name}"),
                    env_fingerprint: "fp".to_string(),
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
                    runtime_generation: None,
                    runtime_object_id: None,
                    agent_object_id: None,
                    agent_state: Default::default(),
                    mode1_recipes: Default::default(),
                    keeper_protocol_version: state::KEEPER_PROTOCOL_VERSION,
                    agent_stripped_runtime_env: Vec::new(),
                    agent_shell: None,
                    runtime_host_libraries: Vec::new(),
                    local_temp: None,
                    macos_sdk_grant: None,
                    brew_prefix: None,
                    brew_hosts: Vec::new(),
                    host_shell_grants: Vec::new(),
                    session_locale: None,
                    trust_state: None,
                    manifest_sha256: None,
                    approval_timestamp: None,
                    not_applied: Vec::new(),
                    manifest_visibility: None,
                    provider: None,
                    network_isolated: None,
                    declared_ports: Vec::new(),
                    service_port_bindings: Vec::new(),
                },
            )
            .unwrap();
        }

        // ps() itself reads $HOME/.local/share/devcroft; verify the
        // scan+sort+meta-join logic against this scratch root directly by
        // replicating its body rather than touching the real data dir.
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&root).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let paths = StatePaths::in_dir(entry.path());
            let keeper = keeper_status(&paths).unwrap();
            let project_root = state::read_meta(&paths.meta)
                .unwrap()
                .map(|m| m.project_root);
            out.push((name, keeper, project_root));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));

        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0, "alpha");
        assert_eq!(out[0].1, KeeperStatus::None);
        assert_eq!(out[0].2, Some("/proj/alpha".to_string()));
        assert_eq!(out[1].0, "zeta");
        assert_eq!(out[1].2, Some("/proj/zeta".to_string()));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn keeper_status_healthy_reports_uptime_and_session_count() {
        let paths = tempdir("keeper-status-healthy");
        let listener = UnixListener::bind(&paths.socket).unwrap();
        state::write_pidfile(&paths.pidfile, std::process::id() as libc::pid_t).unwrap();

        // Stands in for a real keeper answering `Query` — the real
        // request/response path is covered by
        // `keeper::connection::tests::query_reports_uptime_and_live_sessions_without_registering_one`
        // and the `tests/lifecycle_status.rs` integration test; this one
        // is about `keeper_status`'s own health-branch -> query wiring.
        // `state::health`'s own liveness probe connects and disconnects
        // without sending anything first, so this must tolerate (not
        // just handle) more than one accepted connection.
        let server = std::thread::spawn(move || {
            loop {
                let (mut stream, _) = listener.accept().unwrap();
                match protocol::read_frame(&mut stream) {
                    Ok(Frame::Query) => {
                        protocol::write_frame(
                            &mut stream,
                            &Frame::QueryResult(QueryResult {
                                uptime_secs: 42,
                                sessions: vec![],
                            }),
                        )
                        .unwrap();
                        return;
                    }
                    Ok(other) => panic!("expected Query, got {other:?}"),
                    Err(_) => continue, // the health-probe connection
                }
            }
        });

        let result = keeper_status(&paths).unwrap();
        assert_eq!(
            result,
            KeeperStatus::Healthy {
                uptime_secs: 42,
                session_count: 0
            }
        );

        server.join().unwrap();
    }

    #[test]
    fn escape_terminal_controls_renders_c0_and_c1_visibly_and_keeps_text() {
        let input = b"line1\tcol2\n\x1b]7501;state=working\x1b\\\x07\x9d7501;state=done\x9c\xc2\x9d\x7f\xe2\x80\x94\n";
        let escaped = escape_terminal_controls(input);
        let s = std::str::from_utf8(&escaped).unwrap();
        assert_eq!(
            s,
            "line1\tcol2\n\\x1b]7501;state=working\\x1b\\\\x07\\x9d7501;state=done\\x9c\\x9d\\x7f\u{2014}\n"
        );
        assert!(!escaped.contains(&0x1b));
        assert!(!escaped.contains(&0x07));
        assert!(!escaped.contains(&0x9d));
        assert!(!escaped.contains(&0x7f));
    }
}
