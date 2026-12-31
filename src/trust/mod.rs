//! Manifest approval and admission (`add-manifest-approval`).
//!
//! Every checkout's `devcroft.toml` is `untrusted` until the user explicitly
//! approves those exact bytes for that exact checkout via `devcroft trust`.
//!
//! - Approvals live in `<data_dir>/trust/` (baseline-denied to sandboxes).
//! - Each record binds canonical root, directory `(st_dev, st_ino)` and birth
//!   time where reported, a random checkout id stored at
//!   `<root>/.devcroft/checkout-id` (protected inside sandboxes like the
//!   manifest), and the SHA-256 of the single read that was parsed.
//! - Invalidation is sticky (D4): `up` seeing a hash other than the approved
//!   one flips `approved` → `invalidated` permanently; reverting the bytes
//!   does not restore trust. Attach checks are read-only and never flip the
//!   record.
//! - Admission produces an [`EffectiveManifest`] (D5); later phases consume
//!   only that sanitized type.

pub mod git_protect;

pub use git_protect::{
    ProtectedKind, ProtectedPath, collect_untrusted_git_protections, manifest_protected_paths,
    preview_untrusted_git_protections,
};

use std::fmt;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{LoadedManifest, Manifest, NetworkDefault, NetworkLoopback};

/// Random checkout identity file written only by `devcroft trust` (D2).
pub const CHECKOUT_ID_REL: &str = ".devcroft/checkout-id";

/// Whether a checkout's manifest bytes were approved for this generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrustState {
    Trusted,
    Untrusted,
}

impl fmt::Display for TrustState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TrustState::Trusted => f.write_str("trusted"),
            TrustState::Untrusted => f.write_str("untrusted"),
        }
    }
}

/// Persisted state of an approval record in `<data_dir>/trust/` (D3, D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalState {
    Approved,
    Invalidated,
    Revoked,
}

impl fmt::Display for ApprovalState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApprovalState::Approved => f.write_str("approved"),
            ApprovalState::Invalidated => f.write_str("invalidated"),
            ApprovalState::Revoked => f.write_str("revoked"),
        }
    }
}

/// Identity of a single checkout directory (D2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutIdentity {
    pub canonical_root: PathBuf,
    pub dev: u64,
    pub ino: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub birthtime_nanos: Option<i128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_id: Option<String>,
}

/// One widening grant that approval enables (never holds secret values).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct GrantSummary {
    pub key: String,
    pub summary: String,
}

/// One manifest key that admission did not apply for an untrusted checkout (D5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotApplied {
    pub key: String,
    pub summary: String,
    /// Optional domain names withheld (used by `policy --render` and `why --host`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
}

/// Approval record persisted under `<data_dir>/trust/<hash>.json` (D3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub canonical_root: String,
    pub identity: CheckoutIdentity,
    pub approved_sha256: String,
    pub approved_at_unix: u64,
    pub state: ApprovalState,
    #[serde(default)]
    pub effective_grants: Vec<GrantSummary>,
}

/// What changed between an earlier approval record and the candidate manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalDiff {
    pub previous_state: ApprovalState,
    pub previous_sha256: String,
    pub added: Vec<GrantSummary>,
    pub removed: Vec<GrantSummary>,
}

/// Result of admission: the sole manifest view later phases may consume (D5).
#[derive(Debug, Clone)]
pub struct EffectiveManifest {
    pub manifest: Manifest,
    pub trust_state: TrustState,
    pub manifest_sha256: String,
    pub project_root: PathBuf,
    pub approval_timestamp: Option<u64>,
    pub not_applied: Vec<NotApplied>,
    pub just_invalidated: bool,
    pub approval_state: Option<ApprovalState>,
}

/// Errors from inspecting, reading, or updating trust records.
#[derive(Debug)]
pub enum TrustError {
    Io(io::Error),
    InvalidData(String),
}

impl From<io::Error> for TrustError {
    fn from(e: io::Error) -> Self {
        TrustError::Io(e)
    }
}

impl fmt::Display for TrustError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TrustError::Io(e) => write!(f, "{e}"),
            TrustError::InvalidData(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for TrustError {}

/// Returns `true` for `[env.vars]` names that admission strips for untrusted
/// checkouts because they redirect runtime loading or TLS trust (D5).
pub fn is_restricted_untrusted_env_var(name: &str) -> bool {
    name.starts_with("LD_")
        || name.starts_with("DYLD_")
        || matches!(
            name,
            "SSL_CERT_FILE" | "SSL_CERT_DIR" | "NODE_EXTRA_CA_CERTS"
        )
}

/// Returns `true` for providers whose host-side phases evaluate repository
/// definitions or fetch from repository-chosen URLs (D12).
pub fn is_evaluator_or_dynamic_provider(provider: &str) -> bool {
    matches!(provider, "nix" | "flox" | "devbox" | "devenv" | "mise")
}

/// Directory holding all checkout approval records (`<data_dir>/trust`).
pub fn trust_store_dir() -> Result<PathBuf, TrustError> {
    Ok(crate::lifecycle::data_dir()?.join("trust"))
}

fn record_path_in(store_dir: &Path, canonical_root: &Path) -> PathBuf {
    let hex: String = Sha256::digest(canonical_root.as_os_str().as_encoded_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    store_dir.join(format!("{hex}.json"))
}

fn birthtime_nanos(meta: &std::fs::Metadata) -> Option<i128> {
    let created = meta.created().ok()?;
    let dur = created.duration_since(UNIX_EPOCH).ok()?;
    Some(i128::try_from(dur.as_nanos()).unwrap_or(i128::MAX))
}

fn read_checkout_id_file(canonical_root: &Path) -> Option<String> {
    let path = canonical_root.join(CHECKOUT_ID_REL);
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return None;
    }
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    let trimmed = text.trim();
    if trimmed.len() == 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

/// Inspect a checkout's directory identity without writing anything.
pub fn inspect_checkout(project_root: &Path) -> Result<CheckoutIdentity, TrustError> {
    let canonical_root = project_root.canonicalize()?;
    let meta = std::fs::metadata(&canonical_root)?;
    let checkout_id = read_checkout_id_file(&canonical_root);
    Ok(CheckoutIdentity {
        canonical_root: canonical_root.clone(),
        dev: meta.dev(),
        ino: meta.ino(),
        birthtime_nanos: birthtime_nanos(&meta),
        checkout_id,
    })
}

/// Ensure `<canonical_root>/.devcroft/checkout-id` exists (called ONLY by `devcroft trust`).
pub fn ensure_checkout_id(canonical_root: &Path) -> Result<String, TrustError> {
    if let Some(existing) = read_checkout_id_file(canonical_root) {
        return Ok(existing);
    }
    let devcroft_dir = canonical_root.join(".devcroft");
    if !devcroft_dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(&devcroft_dir)?;
    }
    let id_bytes: [u8; 16] = rand::random();
    let id: String = id_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let path = canonical_root.join(CHECKOUT_ID_REL);
    write_file_atomic(&path, format!("{id}\n").as_bytes(), 0o600)?;
    Ok(id)
}

fn write_file_atomic(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    let tmp = parent.join(format!(
        ".{}.tmp.{}.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp"),
        std::process::id(),
        rand::random::<u64>()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(mode)
        .open(&tmp)?;
    use std::io::Write;
    let res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn identity_matches(recorded: &CheckoutIdentity, current: &CheckoutIdentity) -> bool {
    if recorded.canonical_root != current.canonical_root {
        return false;
    }
    if recorded.dev != current.dev || recorded.ino != current.ino {
        return false;
    }
    if let (Some(a), Some(b)) = (recorded.birthtime_nanos, current.birthtime_nanos)
        && a != b
    {
        return false;
    }
    recorded.checkout_id.is_some() && recorded.checkout_id == current.checkout_id
}

fn read_record_in(
    store_dir: &Path,
    canonical_root: &Path,
) -> Result<Option<ApprovalRecord>, TrustError> {
    let path = record_path_in(store_dir, canonical_root);
    match std::fs::read_to_string(&path) {
        Ok(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| TrustError::InvalidData(format!("reading {}: {e}", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(TrustError::Io(e)),
    }
}

fn write_record_in(store_dir: &Path, record: &ApprovalRecord) -> Result<(), TrustError> {
    if !store_dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(store_dir)?;
    }
    let path = record_path_in(store_dir, &record.identity.canonical_root);
    let json = serde_json::to_vec_pretty(record)
        .map_err(|e| TrustError::InvalidData(format!("serializing approval record: {e}")))?;
    write_file_atomic(&path, &json, 0o600)?;
    Ok(())
}

/// Read the approval record for `project_root`, if any, without creating or modifying it.
pub fn read_record(project_root: &Path) -> Result<Option<ApprovalRecord>, TrustError> {
    let canon = project_root.canonicalize()?;
    let store = trust_store_dir()?;
    read_record_in(&store, &canon)
}

/// Summarize the widening grants a manifest requests (never includes secret values).
pub fn summarize_grants(manifest: &Manifest, has_own_netns: bool) -> Vec<GrantSummary> {
    let mut out = Vec::new();
    if manifest.network.default == NetworkDefault::Allow {
        out.push(GrantSummary {
            key: "network.default".to_string(),
            summary: "allow".to_string(),
        });
    }
    if !manifest.network.allow.is_empty() {
        out.push(GrantSummary {
            key: "network.allow".to_string(),
            summary: manifest.network.allow.join(", "),
        });
    }
    if manifest.network.loopback == NetworkLoopback::Any {
        out.push(GrantSummary {
            key: "network.loopback".to_string(),
            summary: "any".to_string(),
        });
    }
    if !has_own_netns && !manifest.network.ports.is_empty() {
        let ports: Vec<String> = manifest.network.ports.iter().map(u16::to_string).collect();
        out.push(GrantSummary {
            key: "network.ports".to_string(),
            summary: format!("{} (shared loopback)", ports.join(", ")),
        });
    }
    for (svc, sp) in &manifest.network.services {
        if sp.expose {
            out.push(GrantSummary {
                key: format!("network.services.{svc}.expose"),
                summary: "host exposure".to_string(),
            });
        }
        if !has_own_netns && (sp.port.is_some() || sp.var.is_some()) {
            out.push(GrantSummary {
                key: format!("network.services.{svc}"),
                summary: "shared-loopback service port".to_string(),
            });
        }
    }
    if !manifest.provisioning.network.allow.is_empty() {
        out.push(GrantSummary {
            key: "provisioning.network.allow".to_string(),
            summary: manifest.provisioning.network.allow.join(", "),
        });
    }
    if !manifest.env.forward.is_empty() {
        out.push(GrantSummary {
            key: "env.forward".to_string(),
            summary: manifest.env.forward.join(", "),
        });
    }
    if manifest.ssh.forward_agent {
        out.push(GrantSummary {
            key: "ssh.forward_agent".to_string(),
            summary: "SSH agent socket forwarding".to_string(),
        });
    }
    if let Some(pixi) = &manifest.env.pixi
        && let Some(sdk) = &pixi.macos_sdk
        && sdk.is_enabled()
    {
        out.push(GrantSummary {
            key: "env.pixi.macos_sdk".to_string(),
            summary: sdk.display_value().to_string(),
        });
    }
    for k in manifest.env.vars.keys() {
        if is_restricted_untrusted_env_var(k) {
            out.push(GrantSummary {
                key: format!("env.vars.{k}"),
                summary: "loader/trust-store override".to_string(),
            });
        }
    }
    out.sort();
    out
}

/// Compute the diff between an earlier approval record (if any) and candidate grants.
pub fn diff_grants(
    previous: Option<&ApprovalRecord>,
    next: &[GrantSummary],
) -> Option<ApprovalDiff> {
    let prev = previous?;
    let added: Vec<GrantSummary> = next
        .iter()
        .filter(|g| !prev.effective_grants.contains(g))
        .cloned()
        .collect();
    let removed: Vec<GrantSummary> = prev
        .effective_grants
        .iter()
        .filter(|g| !next.contains(g))
        .cloned()
        .collect();
    Some(ApprovalDiff {
        previous_state: prev.state,
        previous_sha256: prev.approved_sha256.clone(),
        added,
        removed,
    })
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Approve `loaded` for its checkout in the default trust store (`devcroft trust`).
pub fn approve(
    loaded: &LoadedManifest,
    has_own_netns: bool,
) -> Result<(ApprovalRecord, Option<ApprovalDiff>), TrustError> {
    let store = trust_store_dir()?;
    approve_in(&store, loaded, has_own_netns)
}

fn approve_in(
    store_dir: &Path,
    loaded: &LoadedManifest,
    has_own_netns: bool,
) -> Result<(ApprovalRecord, Option<ApprovalDiff>), TrustError> {
    let canonical_root = loaded.project_root.canonicalize()?;
    let previous = read_record_in(store_dir, &canonical_root)?;
    let _checkout_id = ensure_checkout_id(&canonical_root)?;
    let identity = inspect_checkout(&canonical_root)?;
    let effective_grants = summarize_grants(&loaded.manifest, has_own_netns);
    let diff = diff_grants(previous.as_ref(), &effective_grants);
    let record = ApprovalRecord {
        canonical_root: canonical_root.to_string_lossy().into_owned(),
        identity,
        approved_sha256: loaded.sha256.clone(),
        approved_at_unix: now_unix(),
        state: ApprovalState::Approved,
        effective_grants,
    };
    write_record_in(store_dir, &record)?;
    Ok((record, diff))
}

/// Revoke approval for `project_root` (`devcroft trust --revoke`).
pub fn revoke(project_root: &Path) -> Result<Option<ApprovalRecord>, TrustError> {
    let store = trust_store_dir()?;
    revoke_in(&store, project_root)
}

fn revoke_in(store_dir: &Path, project_root: &Path) -> Result<Option<ApprovalRecord>, TrustError> {
    let canonical_root = project_root.canonicalize()?;
    let Some(mut record) = read_record_in(store_dir, &canonical_root)? else {
        return Ok(None);
    };
    record.state = ApprovalState::Revoked;
    write_record_in(store_dir, &record)?;
    Ok(Some(record))
}

/// Admit `loaded` for `up`: performs sticky invalidation (D4) when an
/// `approved` record matches the checkout identity but its hash differs.
pub fn admit_for_up(
    loaded: &LoadedManifest,
    has_own_netns: bool,
) -> Result<EffectiveManifest, TrustError> {
    let store = trust_store_dir()?;
    admit_in(&store, loaded, has_own_netns, true)
}

/// Admit `loaded` without mutating any approval record (for `policy --render`,
/// `why`, `status`, and attach checks).
pub fn admit_read_only(
    loaded: &LoadedManifest,
    has_own_netns: bool,
) -> Result<EffectiveManifest, TrustError> {
    let store = trust_store_dir()?;
    admit_in(&store, loaded, has_own_netns, false)
}

fn admit_in(
    store_dir: &Path,
    loaded: &LoadedManifest,
    has_own_netns: bool,
    persist_invalidation: bool,
) -> Result<EffectiveManifest, TrustError> {
    let canonical_root = loaded.project_root.canonicalize()?;
    let current_id = inspect_checkout(&canonical_root)?;
    let existing = read_record_in(store_dir, &canonical_root)?;

    let mut trust_state = TrustState::Untrusted;
    let mut approval_timestamp = None;
    let mut just_invalidated = false;
    let mut approval_state = None;

    if let Some(mut rec) = existing
        && identity_matches(&rec.identity, &current_id)
    {
        approval_state = Some(rec.state);
        match rec.state {
            ApprovalState::Approved if rec.approved_sha256 == loaded.sha256 => {
                trust_state = TrustState::Trusted;
                approval_timestamp = Some(rec.approved_at_unix);
            }
            ApprovalState::Approved => {
                just_invalidated = true;
                approval_state = Some(ApprovalState::Invalidated);
                if persist_invalidation {
                    rec.state = ApprovalState::Invalidated;
                    write_record_in(store_dir, &rec)?;
                }
            }
            ApprovalState::Invalidated | ApprovalState::Revoked => {}
        }
    }

    Ok(build_effective(
        loaded.manifest.clone(),
        trust_state,
        loaded.sha256.clone(),
        canonical_root,
        approval_timestamp,
        just_invalidated,
        approval_state,
        has_own_netns,
    ))
}

/// Clear widening keys from `manifest` for an untrusted checkout (D5),
/// returning the list of keys that were not applied.
pub fn sanitize_untrusted_in_place(
    manifest: &mut Manifest,
    has_own_netns: bool,
) -> Vec<NotApplied> {
    let mut not_applied = Vec::new();
    if manifest.network.default == NetworkDefault::Allow {
        manifest.network.default = NetworkDefault::Deny;
        not_applied.push(NotApplied {
            key: "network.default".to_string(),
            summary: "allow (reset to deny)".to_string(),
            hosts: Vec::new(),
        });
    }
    if !manifest.network.allow.is_empty() {
        let hosts = std::mem::take(&mut manifest.network.allow);
        not_applied.push(NotApplied {
            key: "network.allow".to_string(),
            summary: format!("{} host(s): {}", hosts.len(), hosts.join(", ")),
            hosts,
        });
    }
    if manifest.network.loopback == NetworkLoopback::Any {
        manifest.network.loopback = NetworkLoopback::Declared;
        not_applied.push(NotApplied {
            key: "network.loopback".to_string(),
            summary: "any (reset to declared)".to_string(),
            hosts: Vec::new(),
        });
    }
    let mut services_to_remove = Vec::new();
    for (svc, sp) in &mut manifest.network.services {
        if sp.expose {
            sp.expose = false;
            not_applied.push(NotApplied {
                key: format!("network.services.{svc}.expose"),
                summary: "host exposure".to_string(),
                hosts: Vec::new(),
            });
        }
        if !has_own_netns {
            not_applied.push(NotApplied {
                key: format!("network.services.{svc}"),
                summary: "shared-loopback service port".to_string(),
                hosts: Vec::new(),
            });
            services_to_remove.push(svc.clone());
        }
    }
    for svc in services_to_remove {
        manifest.network.services.remove(&svc);
    }
    if !has_own_netns && !manifest.network.ports.is_empty() {
        let ports = std::mem::take(&mut manifest.network.ports);
        let names: Vec<String> = ports.iter().map(u16::to_string).collect();
        not_applied.push(NotApplied {
            key: "network.ports".to_string(),
            summary: format!(
                "{} shared-loopback port(s): {}",
                names.len(),
                names.join(", ")
            ),
            hosts: Vec::new(),
        });
    }
    if !manifest.provisioning.network.allow.is_empty() {
        let hosts = std::mem::take(&mut manifest.provisioning.network.allow);
        not_applied.push(NotApplied {
            key: "provisioning.network.allow".to_string(),
            summary: format!("{} host(s): {}", hosts.len(), hosts.join(", ")),
            hosts,
        });
    }
    if !manifest.env.forward.is_empty() {
        let vars = std::mem::take(&mut manifest.env.forward);
        not_applied.push(NotApplied {
            key: "env.forward".to_string(),
            summary: format!("{} variable(s): {}", vars.len(), vars.join(", ")),
            hosts: Vec::new(),
        });
    }
    if manifest.ssh.forward_agent {
        manifest.ssh.forward_agent = false;
        not_applied.push(NotApplied {
            key: "ssh.forward_agent".to_string(),
            summary: "SSH agent socket forwarding".to_string(),
            hosts: Vec::new(),
        });
    }
    if let Some(pixi) = &mut manifest.env.pixi
        && pixi
            .macos_sdk
            .as_ref()
            .is_some_and(crate::config::MacosSdkSelector::is_enabled)
    {
        pixi.macos_sdk = None;
        not_applied.push(NotApplied {
            key: "env.pixi.macos_sdk".to_string(),
            summary: "host macOS SDK grant".to_string(),
            hosts: Vec::new(),
        });
    }
    let restricted_keys: Vec<String> = manifest
        .env
        .vars
        .keys()
        .filter(|k| is_restricted_untrusted_env_var(k))
        .cloned()
        .collect();
    for k in restricted_keys {
        manifest.env.vars.remove(&k);
        not_applied.push(NotApplied {
            key: format!("env.vars.{k}"),
            summary: "loader/trust-store override".to_string(),
            hosts: Vec::new(),
        });
    }
    not_applied
}

#[allow(clippy::too_many_arguments)]
fn build_effective(
    mut manifest: Manifest,
    trust_state: TrustState,
    manifest_sha256: String,
    project_root: PathBuf,
    approval_timestamp: Option<u64>,
    just_invalidated: bool,
    approval_state: Option<ApprovalState>,
    has_own_netns: bool,
) -> EffectiveManifest {
    let not_applied = if trust_state == TrustState::Untrusted {
        sanitize_untrusted_in_place(&mut manifest, has_own_netns)
    } else {
        Vec::new()
    };

    EffectiveManifest {
        manifest,
        trust_state,
        manifest_sha256,
        project_root,
        approval_timestamp,
        not_applied,
        just_invalidated,
        approval_state,
    }
}

/// Check attach admission (D8): read-only, never mutates approval records.
///
/// Refuses when:
/// - `cwd` lies inside a checkout whose canonical root differs from `meta.project_root`;
/// - `meta.trust_state` is `Trusted` and the current manifest bytes on disk no
///   longer hash to `meta.manifest_sha256`, or the checkout's approval record
///   is no longer `Approved` for that hash.
pub fn check_attach(
    sandbox_name: &str,
    cwd: &Path,
    meta: &crate::lifecycle::Meta,
) -> Result<(), String> {
    let store = trust_store_dir().map_err(|e| format!("reading trust store: {e}"))?;
    check_attach_in(&store, sandbox_name, cwd, meta)
}

fn check_attach_in(
    store_dir: &Path,
    sandbox_name: &str,
    cwd: &Path,
    meta: &crate::lifecycle::Meta,
) -> Result<(), String> {
    check_attach_recorded_in(
        store_dir,
        sandbox_name,
        cwd,
        Path::new(&meta.project_root),
        meta.trust_state == Some(TrustState::Trusted),
        meta.manifest_sha256.as_deref(),
    )
}

/// Attach admission (D8) for a VM instance, which records its own root and
/// the approved manifest it started with (`None` when it started untrusted).
pub fn check_vm_attach(
    sandbox_name: &str,
    cwd: &Path,
    project_root: &Path,
    trusted_manifest_sha256: Option<&str>,
) -> Result<(), String> {
    let store = trust_store_dir().map_err(|e| format!("reading trust store: {e}"))?;
    check_attach_recorded_in(
        &store,
        sandbox_name,
        cwd,
        project_root,
        trusted_manifest_sha256.is_some(),
        trusted_manifest_sha256,
    )
}

fn check_attach_recorded_in(
    store_dir: &Path,
    sandbox_name: &str,
    cwd: &Path,
    project_root: &Path,
    started_trusted: bool,
    manifest_sha256: Option<&str>,
) -> Result<(), String> {
    let recorded_root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());

    // If cwd is inside a checkout, it must match the sandbox's recorded root.
    if let Ok(manifest_path) = crate::config::discover(cwd)
        && let Some(discovered_parent) = manifest_path.parent()
    {
        let discovered_root = discovered_parent
            .canonicalize()
            .unwrap_or_else(|_| discovered_parent.to_path_buf());
        if discovered_root != recorded_root {
            return Err(format!(
                "sandbox `{sandbox_name}` belongs to a different project root\n  \
                 recorded: {}\n   current: {}\n\
                 use `--name <other>` (or target the right sandbox with `--sandbox <name>`)",
                recorded_root.display(),
                discovered_root.display()
            ));
        }
    }

    // Untrusted generations are attachable regardless of current manifest bytes.
    if !started_trusted {
        return Ok(());
    }

    let Some(recorded_hash) = manifest_sha256 else {
        return Err(format!(
            "sandbox `{sandbox_name}` started trusted without a recorded manifest hash; \
             run `devcroft down` followed by `devcroft up` (starts untrusted), or \
             `devcroft trust` followed by `devcroft up --recreate`"
        ));
    };

    let loaded = crate::config::load_verified_at(&recorded_root).map_err(|e| {
        format!(
            "sandbox `{sandbox_name}` started trusted, but its manifest could not be verified ({e}); \
             existing sessions stay running. Run `devcroft down` followed by `devcroft up` \
             (starts untrusted), or `devcroft trust` followed by `devcroft up --recreate`"
        )
    })?;
    if loaded.sha256 != recorded_hash {
        return Err(format!(
            "sandbox `{sandbox_name}` started trusted for manifest {recorded_hash}, \
             but the file on disk now hashes to {}; existing sessions stay running. \
             Run `devcroft down` followed by `devcroft up` (starts untrusted), or \
             `devcroft trust` followed by `devcroft up --recreate`",
            loaded.sha256
        ));
    }

    let current_id = inspect_checkout(&recorded_root)
        .map_err(|e| format!("inspecting checkout {}: {e}", recorded_root.display()))?;
    let rec = read_record_in(store_dir, &recorded_root)
        .map_err(|e| format!("reading approval record: {e}"))?;
    let still_approved = rec.as_ref().is_some_and(|r| {
        identity_matches(&r.identity, &current_id)
            && r.state == ApprovalState::Approved
            && r.approved_sha256 == recorded_hash
    });
    if !still_approved {
        return Err(format!(
            "sandbox `{sandbox_name}` started trusted for manifest {recorded_hash}, \
             but that approval is no longer active; existing sessions stay running. \
             Run `devcroft down` followed by `devcroft up` (starts untrusted), or \
             `devcroft trust` followed by `devcroft up --recreate`"
        ));
    }

    Ok(())
}

/// Whether this platform/host gives a sandbox its own network namespace for `up`.
pub fn default_has_own_netns() -> bool {
    cfg!(target_os = "linux")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "devcroft-trust-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    fn write_manifest(dir: &Path, body: &str) -> LoadedManifest {
        std::fs::write(dir.join(crate::config::MANIFEST_FILE_NAME), body).unwrap();
        crate::config::load_verified_at(dir).unwrap()
    }

    const RICH: &str = "\
[sandbox]
name = \"demo\"
[env]
provider = \"nix\"
forward = [\"MARKER\"]
[env.vars]
SAFE_VAR = \"ok\"
LD_PRELOAD = \"/evil.so\"
DYLD_INSERT_LIBRARIES = \"/evil.dylib\"
SSL_CERT_FILE = \"/evil.pem\"
SSL_CERT_DIR = \"/evil/certs\"
NODE_EXTRA_CA_CERTS = \"/evil-node.pem\"
[network]
default = \"allow\"
allow = [\"example.com\"]
ports = [5432]
[network.services.db]
port = 5432
expose = true
[provisioning.network]
allow = [\"registry.npmjs.org\"]
[ssh]
forward_agent = true
";

    #[test]
    fn untrusted_clears_widening_keys_and_preserves_linux_netns_ports() {
        let root = scratch("effective");
        let store = scratch("store-eff");
        let loaded = write_manifest(&root, RICH);

        // Shared loopback (macOS): ports and services cleared too.
        let eff_shared = admit_in(&store, &loaded, false, false).unwrap();
        assert_eq!(eff_shared.trust_state, TrustState::Untrusted);
        assert_eq!(eff_shared.manifest.network.default, NetworkDefault::Deny);
        assert!(eff_shared.manifest.network.allow.is_empty());
        assert!(eff_shared.manifest.network.ports.is_empty());
        assert!(eff_shared.manifest.network.services.is_empty());
        assert!(eff_shared.manifest.provisioning.network.allow.is_empty());
        assert!(eff_shared.manifest.env.forward.is_empty());
        assert!(!eff_shared.manifest.ssh.forward_agent);
        assert_eq!(
            eff_shared
                .manifest
                .env
                .vars
                .get("SAFE_VAR")
                .map(String::as_str),
            Some("ok")
        );
        for k in [
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "NODE_EXTRA_CA_CERTS",
        ] {
            assert!(!eff_shared.manifest.env.vars.contains_key(k), "{k}");
        }
        assert!(
            eff_shared
                .not_applied
                .iter()
                .any(|n| n.key == "env.forward")
        );
        assert!(
            eff_shared
                .not_applied
                .iter()
                .any(|n| n.key == "network.ports")
        );

        // Own netns (Linux): ports & service binding kept, `expose` cleared.
        let eff_ns = admit_in(&store, &loaded, true, false).unwrap();
        assert_eq!(eff_ns.manifest.network.ports, vec![5432]);
        assert_eq!(eff_ns.manifest.network.services["db"].port, Some(5432));
        assert!(!eff_ns.manifest.network.services["db"].expose);
        assert!(
            eff_ns
                .not_applied
                .iter()
                .any(|n| n.key == "network.services.db.expose")
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn two_worktrees_reclone_invalidation_and_readonly_attach() {
        let a = scratch("wt-a");
        let b = scratch("wt-b");
        let store = scratch("store-wt");
        let body = "[sandbox]\nname = \"demo\"\n[network]\nallow = [\"example.com\"]\n";
        let loaded_a = write_manifest(&a, body);
        let loaded_b = write_manifest(&b, body);

        let (rec, diff) = approve_in(&store, &loaded_a, false).unwrap();
        assert!(diff.is_none());
        assert_eq!(rec.state, ApprovalState::Approved);
        assert!(a.join(CHECKOUT_ID_REL).is_file());

        // A is trusted; B with identical bytes is untrusted.
        assert_eq!(
            admit_in(&store, &loaded_a, false, true)
                .unwrap()
                .trust_state,
            TrustState::Trusted
        );
        assert_eq!(
            admit_in(&store, &loaded_b, false, true)
                .unwrap()
                .trust_state,
            TrustState::Untrusted
        );

        // Removing checkout-id (simulating re-clone reusing inode) makes A untrusted.
        let saved_id = std::fs::read_to_string(a.join(CHECKOUT_ID_REL)).unwrap();
        std::fs::remove_file(a.join(CHECKOUT_ID_REL)).unwrap();
        assert_eq!(
            admit_in(&store, &loaded_a, false, false)
                .unwrap()
                .trust_state,
            TrustState::Untrusted
        );
        std::fs::write(a.join(CHECKOUT_ID_REL), &saved_id).unwrap();

        // Changing 1 byte: read-only check refuses WITHOUT invalidating record.
        let loaded_a_changed = write_manifest(&a, &format!("{body}\n"));
        assert_eq!(
            admit_in(&store, &loaded_a_changed, false, false)
                .unwrap()
                .trust_state,
            TrustState::Untrusted
        );
        assert_eq!(
            read_record_in(&store, &a).unwrap().unwrap().state,
            ApprovalState::Approved
        );

        // Reverting before `up`: still trusted!
        let loaded_a_back = write_manifest(&a, body);
        assert_eq!(
            admit_in(&store, &loaded_a_back, false, false)
                .unwrap()
                .trust_state,
            TrustState::Trusted
        );

        // Now `up` sees the changed byte -> sticky invalidation!
        let loaded_a_changed2 = write_manifest(&a, &format!("{body} "));
        let eff = admit_in(&store, &loaded_a_changed2, false, true).unwrap();
        assert_eq!(eff.trust_state, TrustState::Untrusted);
        assert!(eff.just_invalidated);
        assert_eq!(
            read_record_in(&store, &a).unwrap().unwrap().state,
            ApprovalState::Invalidated
        );

        // Reverting bytes after invalidation does NOT restore trust.
        let loaded_a_reverted = write_manifest(&a, body);
        assert_eq!(
            admit_in(&store, &loaded_a_reverted, false, true)
                .unwrap()
                .trust_state,
            TrustState::Untrusted
        );

        // Re-approve and revoke.
        approve_in(&store, &loaded_a_reverted, false).unwrap();
        assert_eq!(
            admit_in(&store, &loaded_a_reverted, false, false)
                .unwrap()
                .trust_state,
            TrustState::Trusted
        );
        revoke_in(&store, &a).unwrap();
        assert_eq!(
            admit_in(&store, &loaded_a_reverted, false, false)
                .unwrap()
                .trust_state,
            TrustState::Untrusted
        );

        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
        let _ = std::fs::remove_dir_all(&store);
    }
}
